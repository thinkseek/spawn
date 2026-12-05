//! `GET /api/features/truth` ([`feature_truth_answer`]): the feature truth
//! report of a project, behind a bounded cache.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use crate::serve::{BAD_REQUEST, answers, now_ms};

use super::truth_target::resolve_truth_target;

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
/// resolves the project root & registry cleanly, hits a bounded cache keyed by
/// `(root, registry mtime/size, git HEAD, utc_today)`, and produces a deterministic
/// JSON answer with a weak `ETag` (for conditional `If-None-Match` -> `304`).
pub(in crate::serve) fn feature_truth_answer(query: &str) -> answers::Answer {
    let (root, registry_path) = match resolve_truth_target(query) {
        Ok(paths) => paths,
        Err((status, body)) => {
            return answers::Answer {
                status,
                body: body.to_string(),
                etag: None,
            };
        }
    };
    let today = truth_utc_today();
    let cache_lock =
        FEATURE_TRUTH_CACHE.get_or_init(|| Mutex::new(TruthCache::new(MAX_TRUTH_CACHE_ENTRIES)));
    let Ok(key) = build_truth_cache_key(&root, &registry_path, &today) else {
        return compute_truth_answer(&root, &registry_path, None, &today);
    };
    if let Ok(mut cache) = cache_lock.lock()
        && let Some(hit) = cache.get(&key)
    {
        return hit.as_ref().clone();
    }
    let computed = Arc::new(compute_truth_answer(
        &root,
        &registry_path,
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

fn build_truth_payload(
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
