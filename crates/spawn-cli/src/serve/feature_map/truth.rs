//! `GET /api/features/truth` ([`feature_truth_answer`]): the feature truth
//! report of a project, behind a bounded cache.
//!
//! On a thin control plane the deployment serves a precomputed release
//! snapshot ([`FeatureCoverageSource::PrecomputedSnapshot`]): the
//! release-built sibling `feature-truth.json` (the exact payload
//! `spawn features truth` writes, bound to the same commit and registry
//! digest as `feature-coverage.json` and `registry.json`) is loaded through
//! a pinned directory descriptor with `O_NOFOLLOW` and fail-closed binding
//! checks. A missing, unreadable or mismatched truth artifact answers
//! `503 snapshot_truth_unavailable`; the handler never crawls
//! `SPAWN_RSI_DIR` or any other source tree on a snapshot host.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rustix::fs::{CWD, Mode, OFlags};
use serde_json::{Value, json};

use crate::config::FeatureCoverageSource;
use crate::serve::{BAD_REQUEST, answers, now_ms};

use super::truth_target::resolve_truth_source;

/// Bounded in-memory LRU capacity for computed `/api/features/truth` answers.
const MAX_TRUTH_CACHE_ENTRIES: usize = 16;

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

/// Read-only `GET /api/features/truth[?project=<name>|?mission=<id>]` handler:
/// resolves the request's coverage source. A live repository is computed in
/// place behind the bounded cache keyed by `(root, registry mtime/size, git
/// HEAD, utc_today)` with a weak `ETag` (for conditional
/// `If-None-Match` -> `304`). A precomputed snapshot serves the verified
/// sibling `feature-truth.json` or a structured 503.
pub(in crate::serve) fn feature_truth_answer(query: &str) -> answers::Answer {
    let source = match resolve_truth_source(query) {
        Ok(source) => source,
        Err((status, body)) => {
            return answers::Answer {
                status,
                body: body.to_string(),
                etag: None,
            };
        }
    };
    match source {
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => {
            snapshot_truth_answer(&snapshot_path)
        }
        FeatureCoverageSource::LiveRepo { root, registry } => live_truth_answer(&root, &registry),
    }
}

/// The cached live-repository truth path: the same deterministic answer and
/// weak ETag the route always produced for a real checkout.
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

/// The release-built truth artifact's file name, beside
/// `feature-coverage.json` and `registry.json`.
const SNAPSHOT_TRUTH_FILE: &str = "feature-truth.json";

/// Maximum accepted size (64 MiB) for a precomputed `feature-truth.json`
/// (the payload carries the full code-graph findings and production tree).
const MAX_SNAPSHOT_TRUTH_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum accepted size (16 MiB) for the sibling registry bytes read for the
/// binding digest.
const MAX_SNAPSHOT_REGISTRY_BYTES: u64 = 16 * 1024 * 1024;

/// Serve a precomputed snapshot's truth: the verified artifact as the exact
/// `/api/features/truth` payload (re-serialized with its weak ETag), or a
/// fail-closed `503 snapshot_truth_unavailable`.
fn snapshot_truth_answer(snapshot_path: &Path) -> answers::Answer {
    match load_snapshot_truth(snapshot_path) {
        Ok(payload) => answers::answer("/api/features/truth", Ok(payload), BAD_REQUEST),
        Err(error) => answers::Answer {
            status: 503,
            body: json!({
                "error": error,
                "code": "snapshot_truth_unavailable",
            })
            .to_string(),
            etag: None,
        },
    }
}

/// Load and bind the sibling `feature-truth.json` of a coverage snapshot.
///
/// The release directory is opened ONCE and pinned as a directory descriptor
/// (the directory open follows the `current -> releases/<version>` symlink
/// exactly once, pinning the resolved inode across an atomic upgrade). The
/// truth, coverage and registry siblings are then opened from that single
/// descriptor with `O_NOFOLLOW`, fstat-checked as regular files and read
/// once, mirroring [`super::main_landings::MainLandings::of`]. The truth
/// file's `snapshot_head`/`registry_sha256` must equal the coverage
/// snapshot's binding fields and the SHA-256 of the exact registry bytes.
/// Every gap is an error the caller turns into a 503; there is no crawl
/// fallback.
#[allow(clippy::too_many_lines)] // one linear pinned-dir open/read/bind chain, mirroring MainLandings::of
fn load_snapshot_truth(snapshot_path: &Path) -> Result<Value, String> {
    let release_dir = snapshot_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let coverage_name = snapshot_path.file_name().ok_or_else(|| {
        format!(
            "snapshot truth unavailable: coverage snapshot path {} has no file name",
            snapshot_path.display()
        )
    })?;

    let dir_fd = rustix::fs::openat(
        CWD,
        release_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        format!(
            "snapshot truth unavailable: open release directory {}: {error}",
            release_dir.display()
        )
    })?;

    // The truth artifact is a required release member: ENOENT, ELOOP on a
    // symlink, EACCES or a non-regular entry all fail closed.
    let truth_file = super::main_landings::open_release_file(&dir_fd, SNAPSHOT_TRUTH_FILE)
        .map_err(|error| {
            format!(
                "snapshot truth unavailable: open sibling {SNAPSHOT_TRUTH_FILE} through the \
                 pinned release directory with O_NOFOLLOW: {error}; a missing, symlinked or \
                 unreadable truth artifact is refused (no source-tree crawl fallback)"
            )
        })?;
    let truth_bytes =
        read_regular_file_bounded(truth_file, SNAPSHOT_TRUTH_FILE, MAX_SNAPSHOT_TRUTH_BYTES)?;
    let truth: Value = serde_json::from_slice(&truth_bytes).map_err(|error| {
        format!("snapshot truth unavailable: parse {SNAPSHOT_TRUTH_FILE}: {error}")
    })?;
    let truth_head = truth
        .get("snapshot_head")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "snapshot truth unavailable: feature-truth.json lacks a string snapshot_head"
                .to_string()
        })?;
    if !is_git_oid(truth_head) {
        return Err(format!(
            "snapshot truth unavailable: feature-truth.json snapshot_head {truth_head:?} is not a \
             40- or 64-character lowercase hex commit id"
        ));
    }
    let truth_registry_sha = truth
        .get("registry_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "snapshot truth unavailable: feature-truth.json lacks a string registry_sha256"
                .to_string()
        })?;
    if !crate::feature_landings::is_sha256_hex(truth_registry_sha) {
        return Err(format!(
            "snapshot truth unavailable: feature-truth.json registry_sha256 \
             {truth_registry_sha:?} is not 64 lowercase hex characters"
        ));
    }
    // The payload's own git_head (the commit the graph was built from) must
    // name the same release commit when the builder recorded it.
    if let Some(git_head) = truth.get("git_head").and_then(Value::as_str)
        && !git_head.is_empty()
        && git_head != truth_head
    {
        return Err(format!(
            "snapshot truth unavailable: feature-truth.json git_head {git_head:?} does not match \
             its snapshot_head {truth_head:?}"
        ));
    }

    // The coverage snapshot is a required binding member; its strict reader
    // validates schema and the well-formedness of its binding digests.
    let coverage_file =
        super::main_landings::open_release_file(&dir_fd, coverage_name).map_err(|error| {
            format!(
                "snapshot truth unavailable: open coverage snapshot {} through the pinned \
                 release directory with O_NOFOLLOW: {error}",
                snapshot_path.display()
            )
        })?;
    let coverage =
        crate::feature_inventory::load_coverage_snapshot_from_file(coverage_file, snapshot_path)
            .map_err(|error| format!("snapshot truth unavailable: release binding: {error}"))?;
    if coverage.snapshot_head.as_deref() != Some(truth_head) {
        return Err(format!(
            "snapshot truth unavailable: feature-truth.json snapshot_head {truth_head} does not \
             match feature-coverage.json snapshot_head {}",
            coverage.snapshot_head.as_deref().unwrap_or("<absent>")
        ));
    }
    if coverage.registry_sha256.as_deref() != Some(truth_registry_sha) {
        return Err(format!(
            "snapshot truth unavailable: feature-truth.json registry_sha256 \
             {truth_registry_sha} does not match feature-coverage.json registry_sha256 {}",
            coverage.registry_sha256.as_deref().unwrap_or("<absent>")
        ));
    }

    // The sibling registry is required as a regular non-symlink file; its
    // bytes are read once and that same read is hashed and parsed.
    let registry_file =
        super::main_landings::open_release_file(&dir_fd, "registry.json").map_err(|error| {
            format!(
                "snapshot truth unavailable: open sibling registry.json through the pinned \
                 release directory with O_NOFOLLOW: {error}; a symlink or non-regular entry is \
                 refused"
            )
        })?;
    let registry_bytes =
        read_regular_file_bounded(registry_file, "registry.json", MAX_SNAPSHOT_REGISTRY_BYTES)?;
    let registry_sha = crate::feature_landings::sha256_hex(&registry_bytes);
    if registry_sha != truth_registry_sha {
        return Err(format!(
            "snapshot truth unavailable: sibling registry.json sha256 {registry_sha} does not \
             match feature-truth.json registry_sha256 {truth_registry_sha}"
        ));
    }
    let registry: spawn_core::feature_coverage::FeatureRegistry =
        serde_json::from_slice(&registry_bytes).map_err(|error| {
            format!("snapshot truth unavailable: parse sibling registry.json: {error}")
        })?;
    if registry.schema_version != spawn_core::feature_coverage::SCHEMA_VERSION {
        return Err(format!(
            "snapshot truth unavailable: sibling registry.json schema_version {} is not {}",
            registry.schema_version,
            spawn_core::feature_coverage::SCHEMA_VERSION
        ));
    }
    Ok(truth)
}

/// Fstat an opened descriptor (regular file only), enforce a byte cap and
/// read the whole file once. The descriptor was opened with `O_NOFOLLOW`
/// through a pinned directory.
fn read_regular_file_bounded(
    file: std::fs::File,
    name: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let metadata = file
        .metadata()
        .map_err(|error| format!("snapshot truth unavailable: stat {name}: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "snapshot truth unavailable: {name} is not a regular file (symlinks, directories \
             and other non-regular entries are refused by O_NOFOLLOW)"
        ));
    }
    if metadata.len() > max_bytes {
        return Err(format!(
            "snapshot truth unavailable: {name} is {} bytes; maximum allowed is {max_bytes}",
            metadata.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("snapshot truth unavailable: read {name}: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "snapshot truth unavailable: {name} exceeds {max_bytes} bytes"
        ));
    }
    Ok(bytes)
}

fn truth_utc_today() -> String {
    let stamp = crate::backup::Stamp::at(now_ms()).text();
    format!("{}-{}-{}", &stamp[0..4], &stamp[4..6], &stamp[6..8])
}

fn is_git_oid(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn find_git_dirs(root: &Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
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
            let raw_path = Path::new(raw);
            let git_dir = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                dir.join(raw_path)
            };
            let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
                Ok(rel) => {
                    let trimmed = rel.trim();
                    let p = Path::new(trimmed);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        git_dir.join(p)
                    }
                }
                Err(_) => git_dir.clone(),
            };
            return Some((git_dir, common_dir));
        }
        return None;
    }
    None
}

fn lookup_packed_ref(packed_refs: &Path, target_ref: &str) -> Option<String> {
    let contents = std::fs::read_to_string(packed_refs).ok()?;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        let Some((sha, name)) = trimmed.split_once(' ') else {
            continue;
        };
        if name.trim() == target_ref && is_git_oid(sha) {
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
                        if let Ok(target) = std::fs::read_to_string(base.join(rel_ref)) {
                            let sha = target.trim();
                            if is_git_oid(sha) {
                                return Some(sha.to_string());
                            }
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
    let git_head = git_head_sha(&canonical_root);
    Ok(TruthCacheKey {
        canonical_root,
        canonical_registry,
        registry_mtime_nanos,
        registry_size: meta.len(),
        git_head,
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
        let computed = compute_truth_answer(root, registry_path, None, today);
        return (Arc::new(computed), false);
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
    let result = build_truth_payload(root, registry_path, git_head, today);
    answers::answer("/api/features/truth", result, BAD_REQUEST)
}

/// Build the exact `GET /api/features/truth` payload for a live project.
/// The `spawn features truth` CLI reuses this so the release-staged
/// `feature-truth.json` is byte-schema identical to the route's answer
/// (the CLI adds the `snapshot_head` and `registry_sha256` binding fields).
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
    let code_count = |code: &str| by_code.get(code).copied().unwrap_or(0);

    Ok(json!({
        "schema_version": spawn_core::feature_deps::TRUTH_SCHEMA_VERSION,
        "project": registry.boundary.project_name,
        "root": root.display().to_string(),
        "registry_path": registry_path.display().to_string(),
        "git_head": git_head,
        "today": today,
        "projection": truth_report.projection,
        "counts": {
            "error": truth_report.counts.error,
            "warn": truth_report.counts.warn,
            "info": truth_report.counts.info,
            "waived": truth_report.counts.waived,
            "enforced_violations": enforced.len(),
            "under_declared": code_count("under_declared"),
            "implied_only": code_count("implied_only"),
            "test_only_undeclared": code_count("test_only_undeclared"),
            "ghost": code_count("ghost"),
            "inverted": code_count("inverted"),
            "unverifiable": code_count("unverifiable"),
            "static_cycle": code_count("static_cycle"),
            "basis_without_note": code_count("basis_without_note"),
            "kernel_leak": code_count("kernel_leak"),
            "entrypoint_imported": code_count("entrypoint_imported"),
            "waiver_unused": code_count("waiver_unused"),
            "by_code": by_code,
        },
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
    }))
}
