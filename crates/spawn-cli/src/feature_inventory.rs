//! IO adapter, CLI subcommand (`spawn features`), and HTTP payload builders
//! for feature-map file coverage and one-click unassociated-file ("野文件")
//! scanning, and the read-only code graph (`spawn features graph`) that
//! checks the registry's `depends_on` against the code.
//!
//! All pure coverage/consistency logic lives in
//! [`spawn_core::feature_coverage`]. This module performs bounded filesystem
//! walking, git index querying, and atomic registry persistence.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_core::feature_coverage::{
    AssociationUpdate, BoundaryPolicy, CompiledBoundary, FeatureKind, FeatureNode,
    FeatureProvenance, FeatureRegistry, FeatureRelation, InventoryEntry, RelationKind,
    SCHEMA_VERSION, ScanReport, associate_file, looks_like_repo_path, match_exclusion,
    normalize_repo_path, scan_coverage, validate_registry,
};
use spawn_core::feature_deps::{
    self, CodeGraph, Diagnostic, DiagnosticCode, FeatureEdge, FeatureIndex, FileEdge, Finding,
    PurityReport, Scope, TruthCounts, TruthPolicy, TruthReport,
};
use spawn_core::server_error::now_ms;

/// Default registry path relative to the project root.
pub const DEFAULT_REGISTRY_REL: &str = "docs/feature-map/registry.json";

/// Resolve the default project root from `SPAWN_FEATURE_ROOT` or current
/// working directory.
pub fn default_root() -> PathBuf {
    if let Some(root) = crate::config::feature_root_override() {
        return root;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolve the default registry path from `SPAWN_FEATURE_REGISTRY` or
/// `<root>/docs/feature-map/registry.json`.
pub fn default_registry_path(root: &Path) -> PathBuf {
    if let Some(registry) = crate::config::feature_registry_override() {
        return registry;
    }
    root.join(DEFAULT_REGISTRY_REL)
}

/// `path` with its `.` and `..` segments resolved lexically (a `..` drops
/// the segment before it; one past the root stays at the root; a relative
/// path keeps its leading `..`). An empty result is `.`. Only for a path
/// nothing of which exists ([`real_registry_path`]): on disk a `..` after a
/// symlink leaves the link's target, not the link's directory.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normal.components().next_back() {
                Some(Component::Normal(_)) => {
                    normal.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normal.push(".."),
            },
            other => normal.push(other),
        }
    }
    if normal.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normal
    }
}

/// Where `registry` really is: the filesystem's canonical path when it
/// exists, else its canonical parent joined with its file name, else (when
/// neither exists) its lexical normalization. Only for finding the project
/// root: the registry itself is always opened and saved at the path as
/// configured.
fn real_registry_path(registry: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(registry) {
        return real;
    }
    if let (Some(parent), Some(name)) = (registry.parent(), registry.file_name()) {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(real) = fs::canonicalize(parent) {
            return real.join(name);
        }
    }
    normalize_lexically(registry)
}

/// The project root a mission's `--features` registry file belongs to,
/// from where the file really is ([`real_registry_path`]): the directory
/// holding `docs/feature-map/registry.json` when the file sits at that
/// conventional place, else the nearest ancestor that is a repository root
/// (holds `.git`), else the registry's own directory.
pub fn project_root_for_registry(registry: &Path) -> PathBuf {
    let registry = real_registry_path(registry);
    let registry = registry.as_path();
    let conventional: PathBuf = DEFAULT_REGISTRY_REL.split('/').collect();
    if registry.ends_with(&conventional) {
        let depth = conventional.components().count();
        if let Some(root) = registry.ancestors().nth(depth) {
            return if root.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                root.to_path_buf()
            };
        }
    }
    let parent = registry
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(parent)
        .to_path_buf()
}

/// Load and parse a [`FeatureRegistry`] JSON file.
pub fn load_registry(path: &Path) -> Result<FeatureRegistry, String> {
    let raw = fs::read_to_string(path)
        .map_err(|error| format!("read feature registry {}: {error}", path.display()))?;
    let registry: FeatureRegistry = serde_json::from_str(&raw)
        .map_err(|error| format!("parse feature registry {}: {error}", path.display()))?;
    if registry.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported feature registry schema_version {} in {} (expected {SCHEMA_VERSION})",
            registry.schema_version,
            path.display()
        ));
    }
    Ok(registry)
}

fn write_text_atomic(
    path: &Path,
    payload: &str,
    unix_mode: Option<u32>,
    kind: &str,
) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {kind} dir {}: {error}", parent.display()))?;
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));

    let write_res = (|| -> Result<(), String> {
        let mut file = File::create(&tmp_path)
            .map_err(|error| format!("create temp {kind} {}: {error}", tmp_path.display()))?;
        file.write_all(payload.as_bytes())
            .map_err(|error| format!("write temp {kind} {}: {error}", tmp_path.display()))?;
        if let Some(mode) = unix_mode {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(mode))
                    .map_err(|error| {
                        format!("chmod temp {kind} {}: {error}", tmp_path.display())
                    })?;
            }
            #[cfg(not(unix))]
            let _ = mode;
        }
        file.sync_all()
            .map_err(|error| format!("sync temp {kind} {}: {error}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, path).map_err(|error| {
            format!(
                "rename temp {kind} {} -> {}: {error}",
                tmp_path.display(),
                path.display()
            )
        })
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Atomically persist a [`FeatureRegistry`] via sibling temp file + `sync_all`
/// + `rename`.
pub fn save_registry_atomic(path: &Path, registry: &FeatureRegistry) -> Result<(), String> {
    let mut payload = serde_json::to_string_pretty(registry)
        .map_err(|error| format!("serialize feature registry: {error}"))?;
    payload.push('\n');
    write_text_atomic(path, &payload, None, "registry")
}

/// Whether the feature registry can be saved in place by
/// [`save_registry_atomic`], probed against the real filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryWritability {
    /// `true` when both the registry file (if present) and the directory that
    /// holds it accept writes.
    pub writable: bool,
    /// Human-readable explanation when `writable` is `false`.
    pub read_only_reason: Option<String>,
}

/// Probe whether `registry_path` can be atomically rewritten.
///
/// An atomic save creates a sibling temp file and renames it over the
/// registry, so the parent directory must accept new files; the registry
/// file itself must also be writable (a deployed controller tree is made
/// read-only with `chmod a-w` on every file and directory). The probe opens
/// the registry for writing without truncating it and creates then removes a
/// uniquely named probe file beside it: it never changes the registry.
pub fn probe_registry_writable(registry_path: &Path) -> RegistryWritability {
    let read_only = |reason: String| RegistryWritability {
        writable: false,
        read_only_reason: Some(reason),
    };
    if registry_path.exists()
        && let Err(error) = OpenOptions::new().write(true).open(registry_path)
    {
        return read_only(format!(
            "the feature registry {} is read-only ({}); this looks like a deployed controller \
             tree, so associations cannot be saved here: associate files in a writable \
             checkout and deploy again",
            registry_path.display(),
            error.kind()
        ));
    }
    // The nearest existing directory that will hold the registry (a save
    // creates missing parents first).
    let mut dir = match registry_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    while !dir.is_dir() {
        match dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => dir = parent.to_path_buf(),
            _ => {
                dir = PathBuf::from(".");
                break;
            }
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let probe = dir.join(format!(
        // `.tmp` keeps a concurrent scan from ever listing it as a wild file.
        ".registry-write-probe.{}.{nanos}.tmp",
        std::process::id()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            RegistryWritability {
                writable: true,
                read_only_reason: None,
            }
        }
        Err(error) => read_only(format!(
            "the directory {} holding the feature registry is read-only ({}), and an atomic \
             save needs to create a temp file beside the registry; this looks like a deployed \
             controller tree, so associations cannot be saved here: associate files in a \
             writable checkout and deploy again",
            dir.display(),
            error.kind()
        )),
    }
}

/// Query git-tracked files inside `root`, if `root` is inside a git working
/// tree. Non-git fixture directories (and git-archive exports) return an empty
/// tracked set without panicking.
fn git_tracked_files(root: &Path) -> BTreeSet<String> {
    let output = crate::sources::controller_git()
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output();
    let Ok(output) = output else {
        return BTreeSet::new();
    };
    if !output.status.success() {
        return BTreeSet::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|slice| !slice.is_empty())
        .filter_map(|slice| std::str::from_utf8(slice).ok())
        .map(|s| s.replace('\\', "/"))
        .collect()
}

/// Walk ONLY inside `root` without following symlinks, refusing any symlink
/// that escapes `root`, and never reading contents of excluded or secret files.
pub fn collect_inventory(
    root: &Path,
    boundary: &BoundaryPolicy,
) -> Result<Vec<InventoryEntry>, String> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("resolve project root {}: {error}", root.display()))?;
    if !canonical_root.is_dir() {
        return Err(format!(
            "project root {} is not a directory",
            canonical_root.display()
        ));
    }

    let tracked = git_tracked_files(&canonical_root);
    let compiled_boundary = CompiledBoundary::new(boundary);
    let mut entries = Vec::new();
    walk_dir(
        &canonical_root,
        &canonical_root,
        "",
        &compiled_boundary,
        &tracked,
        &mut entries,
    )?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn walk_dir(
    canonical_root: &Path,
    dir: &Path,
    rel_prefix: &str,
    boundary: &CompiledBoundary<'_>,
    tracked: &BTreeSet<String>,
    out: &mut Vec<InventoryEntry>,
) -> Result<(), String> {
    let read_dir =
        fs::read_dir(dir).map_err(|error| format!("read directory {}: {error}", dir.display()))?;

    let mut children: Vec<PathBuf> = Vec::new();
    for item in read_dir {
        let item = item.map_err(|error| format!("read entry in {}: {error}", dir.display()))?;
        children.push(item.path());
    }
    children.sort();

    for child_path in children {
        let Some(name_os) = child_path.file_name() else {
            continue;
        };
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let rel = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };

        let Ok(meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        let file_type = meta.file_type();

        if file_type.is_symlink() {
            // Never follow symlinks escaping the project root, and never crawl
            // symlinked directories.
            match fs::canonicalize(&child_path) {
                Ok(resolved) => {
                    if !resolved.starts_with(canonical_root) {
                        continue;
                    }
                    if resolved.is_file() {
                        let is_excluded = boundary.match_exclusion(&rel).is_some();
                        out.push(InventoryEntry {
                            path: rel.clone(),
                            tracked: !is_excluded && tracked.contains(&rel),
                            size_bytes: if is_excluded { 0 } else { meta.len() },
                            sha256: None,
                        });
                    }
                }
                Err(_) => {
                    // Broken symlink: record only if git-tracked (never traversed).
                    if tracked.contains(&rel) {
                        let is_excluded = boundary.match_exclusion(&rel).is_some();
                        out.push(InventoryEntry {
                            path: rel,
                            tracked: !is_excluded,
                            size_bytes: if is_excluded { 0 } else { meta.len() },
                            sha256: None,
                        });
                    }
                }
            }
            continue;
        }

        if file_type.is_dir() {
            if boundary.match_directory_exclusion(&rel).is_some() {
                // Report excluded subtrees (e.g. .git/, target/, node_modules/,
                // secrets/, rsi/.gate-owner/) once without ever calling read_dir inside.
                out.push(InventoryEntry {
                    path: format!("{rel}/"),
                    tracked: false,
                    size_bytes: 0,
                    sha256: None,
                });
                continue;
            }
            walk_dir(canonical_root, &child_path, &rel, boundary, tracked, out)?;
            continue;
        }

        if file_type.is_file() {
            let is_excluded = boundary.match_exclusion(&rel).is_some();
            out.push(InventoryEntry {
                path: rel.clone(),
                tracked: !is_excluded && tracked.contains(&rel),
                size_bytes: if is_excluded { 0 } else { meta.len() },
                sha256: None,
            });
        }
    }

    Ok(())
}

/// Scan `root` against `registry` and return a complete [`ScanReport`].
pub fn scan_project_root(root: &Path, registry: &FeatureRegistry) -> Result<ScanReport, String> {
    let inventory = collect_inventory(root, &registry.boundary)?;
    Ok(scan_coverage(registry, &inventory, now_ms()))
}

/// Associate `path` with `feature_ids`, save the updated registry atomically,
/// and return both the [`AssociationUpdate`] and refreshed [`ScanReport`].
pub fn associate_and_save(
    root: &Path,
    registry_path: &Path,
    path: &str,
    feature_ids: &[String],
) -> Result<(AssociationUpdate, ScanReport), String> {
    let mut registry = load_registry(registry_path)?;
    let inventory = collect_inventory(root, &registry.boundary)?;
    let update = associate_file(&mut registry, path, feature_ids, &inventory)?;
    save_registry_atomic(registry_path, &registry)?;
    let report = scan_coverage(&registry, &inventory, now_ms());
    Ok((update, report))
}

/// Human-readable reason surfaced when serving a precomputed coverage snapshot.
pub(crate) const PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON: &str = "precomputed feature coverage \
    snapshot is read-only (control plane without local source checkout)";

/// Maximum accepted size (16 MiB) for a precomputed coverage snapshot file.
const MAX_COVERAGE_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;

/// Serialized feature entry inside [`ApiCoveragePayload`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApiCoverageFeature {
    pub id: String,
    pub title: String,
    pub kind: FeatureKind,
    pub parent: Option<String>,
    pub summary: String,
    pub status_note: Option<String>,
    pub file_count: usize,
    #[serde(default)]
    pub relations: Vec<FeatureRelation>,
    #[serde(default)]
    pub provenance: FeatureProvenance,
}

/// Full JSON payload returned by `GET /api/features/coverage`,
/// `POST /api/features/scan`, and `spawn features scan --snapshot`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApiCoveragePayload {
    pub root: String,
    pub registry_path: String,
    pub registry_writable: bool,
    pub read_only_reason: Option<String>,
    pub report: ScanReport,
    pub features: Vec<ApiCoverageFeature>,
    /// The release commit the snapshot was built from. Always present on
    /// release snapshots built inside a git worktree; `None` for live
    /// non-snapshot payloads and for snapshots built in a non-git scratch
    /// directory. Skipped in serialization when `None`, so the live
    /// `/api/features/coverage` byte shape is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_head: Option<String>,
    /// Lowercase 64-hex SHA-256 of the exact registry file bytes the
    /// snapshot was scanned against. Always present on snapshots; `None`
    /// on live payloads. Skipped when `None` for byte-shape stability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_sha256: Option<String>,
}

/// Build the JSON payload served by `GET /api/features/coverage` and
/// `POST /api/features/scan`.
pub fn api_coverage_payload(root: &Path, registry_path: &Path) -> Result<Value, String> {
    let registry = load_registry(registry_path)?;
    let report = scan_project_root(root, &registry)?;
    serialize_api_payload(&build_api_payload_struct(
        &registry,
        &report,
        root,
        registry_path,
        probe_registry_writable(registry_path),
    ))
}

/// Build a read-only precomputed [`ApiCoveragePayload`] directly from a live
/// repo scan for release packaging (`spawn features scan --snapshot`).
///
/// The snapshot is bound to the exact registry bytes (their SHA-256) and,
/// when `root` is a git worktree, to its HEAD commit. The release build
/// writes the same two values into `feature-landings.json`, and the map
/// refuses to read either artifact when the bindings disagree.
pub fn api_coverage_snapshot_payload(
    root: &Path,
    registry_path: &Path,
) -> Result<ApiCoveragePayload, String> {
    let registry = load_registry(registry_path)?;
    let report = scan_project_root(root, &registry)?;
    let mut payload = build_api_payload_struct(
        &registry,
        &report,
        root,
        registry_path,
        RegistryWritability {
            writable: false,
            read_only_reason: Some(PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON.to_string()),
        },
    );
    payload.registry_sha256 = Some(crate::feature_landings::sha256_file_hex(registry_path)?);
    payload.snapshot_head = snapshot_head_for_root(root)?;
    Ok(payload)
}

/// The HEAD commit of `root` when it is a git worktree, as a 40/64-hex id.
/// Returns `Ok(None)` for a directory that is not inside a git repository
/// (scratch unit-test fixtures); fails closed when git reports the
/// directory is a worktree but HEAD cannot be read or is malformed.
pub fn snapshot_head_for_root(root: &Path) -> Result<Option<String>, String> {
    let head_output = crate::sources::controller_git()
        .arg("-C")
        .arg(root)
        .arg("rev-parse")
        .arg("HEAD")
        .output()
        .map_err(|error| format!("git rev-parse HEAD in {}: {error}", root.display()))?;
    if head_output.status.success() {
        let head = String::from_utf8_lossy(&head_output.stdout)
            .trim()
            .to_string();
        if !crate::feature_landings::is_commit_id(&head) {
            return Err(format!(
                "git rev-parse HEAD in {} printed {head:?} where a commit id belongs",
                root.display()
            ));
        }
        return Ok(Some(head));
    }
    let inside_output = crate::sources::controller_git()
        .arg("-C")
        .arg(root)
        .arg("rev-parse")
        .arg("--is-inside-work-tree")
        .output()
        .map_err(|error| {
            format!(
                "git rev-parse --is-inside-work-tree in {}: {error}",
                root.display()
            )
        })?;
    if inside_output.status.success()
        && String::from_utf8_lossy(&inside_output.stdout).trim() == "true"
    {
        return Err(format!(
            "git rev-parse HEAD in {} failed inside a git worktree: {}",
            root.display(),
            String::from_utf8_lossy(&head_output.stderr).trim()
        ));
    }
    Ok(None)
}

/// Read and strictly validate an immutable precomputed coverage snapshot JSON
/// from an already-opened file descriptor, without walking any source
/// directory. Unconditionally marks the payload as non-writable.
///
/// `snapshot_path` is the logical path used in error messages; `file` is the
/// descriptor the caller opened (the release binding opens the sibling
/// through a pinned directory with `O_NOFOLLOW`). The exact metadata,
/// 16 MiB cap, UTF-8 and schema/binding validation of [`load_coverage_snapshot`]
/// is preserved here.
pub(crate) fn load_coverage_snapshot_from_file(
    file: File,
    snapshot_path: &Path,
) -> Result<ApiCoveragePayload, String> {
    use std::io::Read as _;

    let meta = file.metadata().map_err(|error| {
        format!(
            "stat coverage snapshot {}: {error}",
            snapshot_path.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "coverage snapshot {} is not a regular file",
            snapshot_path.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!(
            "coverage snapshot {} is empty",
            snapshot_path.display()
        ));
    }
    if meta.len() > MAX_COVERAGE_SNAPSHOT_BYTES {
        return Err(format!(
            "coverage snapshot {} is {} bytes; maximum allowed is {MAX_COVERAGE_SNAPSHOT_BYTES}",
            snapshot_path.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_COVERAGE_SNAPSHOT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            format!(
                "read coverage snapshot {}: {error}",
                snapshot_path.display()
            )
        })?;
    if bytes.is_empty() {
        return Err(format!(
            "coverage snapshot {} is empty",
            snapshot_path.display()
        ));
    }
    if bytes.len() as u64 > MAX_COVERAGE_SNAPSHOT_BYTES {
        return Err(format!(
            "coverage snapshot {} exceeds {MAX_COVERAGE_SNAPSHOT_BYTES} bytes",
            snapshot_path.display()
        ));
    }
    let raw = String::from_utf8(bytes).map_err(|error| {
        format!(
            "coverage snapshot {} is not valid UTF-8: {error}",
            snapshot_path.display()
        )
    })?;
    let mut payload: ApiCoveragePayload = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "parse coverage snapshot {}: {error}",
            snapshot_path.display()
        )
    })?;
    if payload.report.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported coverage snapshot schema_version {} in {} (expected {SCHEMA_VERSION})",
            payload.report.schema_version,
            snapshot_path.display()
        ));
    }
    // The release binding fields, when present, must be well-formed digests;
    // cross-artifact equality with feature-landings.json is enforced by
    // `MainLandings::of`.
    if let Some(head) = payload.snapshot_head.as_deref()
        && !crate::feature_landings::is_commit_id(head)
    {
        return Err(format!(
            "coverage snapshot {} has invalid snapshot_head {head:?} \
             (expected a 40- or 64-character lowercase hex commit id)",
            snapshot_path.display()
        ));
    }
    if let Some(sha) = payload.registry_sha256.as_deref()
        && !crate::feature_landings::is_sha256_hex(sha)
    {
        return Err(format!(
            "coverage snapshot {} has invalid registry_sha256 {sha:?} \
             (expected 64 lowercase hex characters)",
            snapshot_path.display()
        ));
    }
    let was_writable = payload.registry_writable;
    payload.registry_writable = false;
    let has_reason = payload
        .read_only_reason
        .as_deref()
        .is_some_and(|reason| !reason.trim().is_empty());
    if was_writable || !has_reason {
        payload.read_only_reason = Some(PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON.to_string());
    }
    Ok(payload)
}

/// Open `snapshot_path` and validate it via
/// [`load_coverage_snapshot_from_file`].
pub fn load_coverage_snapshot(snapshot_path: &Path) -> Result<ApiCoveragePayload, String> {
    let file = File::open(snapshot_path).map_err(|error| {
        format!(
            "read coverage snapshot {}: {error}",
            snapshot_path.display()
        )
    })?;
    load_coverage_snapshot_from_file(file, snapshot_path)
}

/// Serve feature coverage from either a live local repository or an immutable
/// precomputed snapshot (closed sum type [`crate::config::FeatureCoverageSource`]).
pub(crate) fn api_coverage_payload_from_source(
    source: &crate::config::FeatureCoverageSource,
) -> Result<Value, String> {
    match source {
        crate::config::FeatureCoverageSource::LiveRepo { root, registry } => {
            api_coverage_payload(root, registry)
        }
        crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => {
            let payload = load_coverage_snapshot(snapshot_path)?;
            serialize_api_payload(&payload)
        }
    }
}

/// Build the JSON payload served by `POST /api/features/associate`.
pub fn api_associate_payload(
    root: &Path,
    registry_path: &Path,
    path: &str,
    feature_ids: &[String],
) -> Result<Value, String> {
    let (update, report) = associate_and_save(root, registry_path, path, feature_ids)?;
    let registry = load_registry(registry_path)?;
    let mut payload = serialize_api_payload(&build_api_payload_struct(
        &registry,
        &report,
        root,
        registry_path,
        probe_registry_writable(registry_path),
    ))?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("update".to_string(), json!(update));
    }
    Ok(payload)
}

fn serialize_api_payload(payload: &ApiCoveragePayload) -> Result<Value, String> {
    serde_json::to_value(payload).map_err(|error| format!("serialize coverage payload: {error}"))
}

fn build_api_payload_struct(
    registry: &FeatureRegistry,
    report: &ScanReport,
    root: &Path,
    registry_path: &Path,
    writability: RegistryWritability,
) -> ApiCoveragePayload {
    let features = registry
        .features
        .iter()
        .map(|node| {
            let active_files = report
                .bidirectional_index
                .feature_to_files
                .get(&node.id)
                .map_or(0, Vec::len);
            ApiCoverageFeature {
                id: node.id.clone(),
                title: node.title.clone(),
                kind: node.kind,
                parent: node.parent.clone(),
                summary: node.summary.clone(),
                status_note: node.status_note.clone(),
                file_count: active_files,
                relations: node.relations.clone(),
                provenance: node.provenance.clone(),
            }
        })
        .collect();
    ApiCoveragePayload {
        root: root.display().to_string(),
        registry_path: registry_path.display().to_string(),
        registry_writable: writability.writable,
        read_only_reason: writability.read_only_reason,
        report: report.clone(),
        features,
        // Live and associate payloads carry no release binding; the
        // snapshot builder fills both fields after construction.
        snapshot_head: None,
        registry_sha256: None,
    }
}

/// The usage of `spawn features`, the only copy (main's help reads it).
/// Note lines after each `spawn features ...` synopsis explain flags and
/// extra subcommands while keeping `main.rs`'s `MORE_USAGE` contract exact.
pub(crate) const USAGE: &str = "\
usage: spawn features scan|check [--root <dir>] [--registry <file>] [--json]
       scan options: [--snapshot] [--out <file>]
       check options: [--deps report|enforce] [--purity report|enforce] [--policy <file>] [--gate <dir>]
       spawn features associate --path <file> --feature <id> [--feature <id>]... [--root <dir>] [--registry <file>] [--json]
       spawn features graph [--root <dir>] [--registry <file>] [--level file|unit|feature] [--from <id|path>] [--to <id|path>] [--feature <id>] [--json]
       spawn features plan-waves [--root <dir>] [--registry <file>] [--json]
       additional subcommands:
         generate [--root <dir>] [--registry <file>] [--apply] [--force] [--json]
         sync [--root <dir>] [--registry <file>] [--apply] [--policy <file>] [--json]
         landings [--root <dir>] [--registry <file>] [--out <file>]   (each card's first-parent commits of HEAD, for a release)
         truth [--root <dir>] [--registry <file>] [--out <file>] [--json]  (the /api/features/truth payload plus snapshot_head and registry_sha256, for feature-truth.json)
         verify --commit <sha> [--repo <path>] [--mission <id>] [--only <id>]... [--signer <id>] [--key <path>] [--dry-run]  (run, sign and store the registry's verification checks)
         observe --mission <id> --commit <40-hex> (--scenario <name> | --file <path> | --route <path>) --status <healthy|red> --source <name> [--detail <text>] [--ttl-secs <secs>]  (record an attributable online runtime probe)
       spawn features truth [--root <dir>] [--registry <file>] [--out <path>] [--json]";

/// Entrypoint for `spawn features <scan|check|associate|graph|plan-waves|generate|sync|landings|truth>`.
pub fn command(args: &[String]) -> Result<i32, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    match sub.as_str() {
        "scan" => cmd_scan(rest),
        "check" => cmd_check(rest),
        "associate" => cmd_associate(rest),
        "graph" => cmd_graph(rest),
        "plan-waves" => cmd_plan_waves(rest),
        "generate" => cmd_generate(rest),
        "sync" => cmd_sync(rest),
        "landings" => cmd_landings(rest),
        "truth" => cmd_truth(rest),
        "verify" => crate::feature_verify::cmd_verify(rest),
        "observe" => crate::feature_observe::cmd_observe(rest),
        other => Err(format!(
            "unknown features subcommand {other:?}; expected scan, check, associate, graph, plan-waves, generate, sync, landings, or truth"
        )),
    }
}

/// `spawn features landings`: write `feature-landings.json`
/// ([`crate::feature_landings`]) for the release built from `--root`'s
/// HEAD, to `--out` (mode 0644, atomically) or standard output.
fn cmd_landings(args: &[String]) -> Result<i32, String> {
    let mut root: Option<PathBuf> = None;
    let mut registry: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let slot = match flag.as_str() {
            "--root" => &mut root,
            "--registry" => &mut registry,
            "--out" => &mut out,
            other => return Err(format!("unexpected argument {other:?}")),
        };
        let value = rest
            .next()
            .ok_or_else(|| format!("{flag} requires a path"))?;
        *slot = Some(PathBuf::from(value));
    }
    let root = root.unwrap_or_else(default_root);
    let registry = registry.unwrap_or_else(|| default_registry_path(&root));
    let registry_doc = load_registry(&registry)?;
    let landings = crate::feature_landings::build(&root, &registry, &registry_doc)?;
    let mut text = serde_json::to_string(&landings)
        .map_err(|error| format!("serialize feature landings: {error}"))?;
    text.push('\n');
    match out {
        Some(out) => write_text_atomic(&out, &text, Some(0o644), "feature landings")?,
        None => print!("{text}"),
    }
    Ok(0)
}

/// `spawn features truth`: build the exact `GET /api/features/truth`
/// payload for a release checkout and write it as `feature-truth.json`
/// (mode 0644, atomically) or print it to standard output.
///
/// The payload is the same builder the serve route uses
/// ([`crate::serve::feature_map::build_truth_payload`]), so the staged
/// artifact preserves the route schema exactly. Two release-binding fields
/// are added at the top level: `snapshot_head` (the 40-lowercase-hex HEAD
/// commit of `--root`, required) and `registry_sha256` (SHA-256 of the
/// exact `--registry` bytes). The control-plane serve loads the sibling
/// `feature-truth.json` only when both bindings match `feature-coverage.json`
/// and the pinned `registry.json`; any mismatch is a fail-closed 503.
fn cmd_truth(args: &[String]) -> Result<i32, String> {
    let mut root: Option<PathBuf> = None;
    let mut registry: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let slot = match flag.as_str() {
            "--root" => &mut root,
            "--registry" => &mut registry,
            "--out" => &mut out,
            // `--json` is accepted for symmetry with the other features
            // subcommands; stdout is always the JSON payload.
            "--json" => continue,
            other => return Err(format!("unexpected argument {other:?}")),
        };
        let value = rest
            .next()
            .ok_or_else(|| format!("{flag} requires a path"))?;
        *slot = Some(PathBuf::from(value));
    }
    let root = root.unwrap_or_else(default_root);
    let registry = registry.unwrap_or_else(|| default_registry_path(&root));
    let head = snapshot_head_for_root(&root)?.ok_or_else(|| {
        format!(
            "spawn features truth requires {} to be a git checkout with a HEAD commit",
            root.display()
        )
    })?;
    if head.len() != 40
        || !head
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(format!(
            "spawn features truth requires a 40-character lowercase hex HEAD commit, got {head:?}"
        ));
    }
    let today = utc_today();
    let mut payload =
        crate::serve::feature_map::build_truth_payload(&root, &registry, Some(&head), &today)?;
    let object = payload
        .as_object_mut()
        .ok_or_else(|| "feature truth payload is not a JSON object".to_string())?;
    object.insert("snapshot_head".to_string(), json!(head));
    object.insert(
        "registry_sha256".to_string(),
        json!(crate::feature_landings::sha256_file_hex(&registry)?),
    );
    let mut text = serde_json::to_string_pretty(&payload)
        .map_err(|error| format!("serialize feature truth: {error}"))?;
    text.push('\n');
    match out {
        Some(out) => write_text_atomic(&out, &text, Some(0o644), "feature truth")?,
        None => print!("{text}"),
    }
    Ok(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateMode {
    Off,
    Report,
    Enforce,
}

impl GateMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Report => "report",
            Self::Enforce => "enforce",
        }
    }
}

fn parse_gate_mode(flag: &str, value: Option<&str>) -> Result<GateMode, String> {
    match value {
        None => Ok(GateMode::Off),
        Some("report") => Ok(GateMode::Report),
        Some("enforce") => Ok(GateMode::Enforce),
        Some(other) => Err(format!("--{flag} {other:?} is not report or enforce")),
    }
}

struct ScanOpts {
    root: PathBuf,
    registry: PathBuf,
    json: bool,
    snapshot: bool,
    out: Option<PathBuf>,
}

fn parse_scan_opts(args: &[String]) -> Result<ScanOpts, String> {
    let mut root: Option<PathBuf> = None;
    let mut registry: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut json_out = false;
    let mut snapshot = false;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--root" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--root requires a directory path".to_string())?;
                root = Some(PathBuf::from(value));
            }
            "--registry" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--registry requires a file path".to_string())?;
                registry = Some(PathBuf::from(value));
            }
            "--out" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--out requires a file path".to_string())?;
                out = Some(PathBuf::from(value));
            }
            "--json" => json_out = true,
            "--snapshot" => snapshot = true,
            other => return Err(format!("unexpected argument {other:?}")),
        }
        idx += 1;
    }
    if out.is_some() && !snapshot && !json_out {
        return Err("--out requires --snapshot or --json".to_string());
    }
    let root = root.unwrap_or_else(default_root);
    let registry = registry.unwrap_or_else(|| default_registry_path(&root));
    Ok(ScanOpts {
        root,
        registry,
        json: json_out,
        snapshot,
        out,
    })
}

fn cmd_scan(args: &[String]) -> Result<i32, String> {
    let opts = parse_scan_opts(args)?;
    let rendered = if opts.snapshot {
        let payload = api_coverage_snapshot_payload(&opts.root, &opts.registry)?;
        Some(
            serde_json::to_string_pretty(&payload)
                .map_err(|error| format!("serialize coverage snapshot: {error}"))?,
        )
    } else if opts.json {
        let registry = load_registry(&opts.registry)?;
        let report = scan_project_root(&opts.root, &registry)?;
        Some(
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("serialize scan report: {error}"))?,
        )
    } else {
        let registry = load_registry(&opts.registry)?;
        let report = scan_project_root(&opts.root, &registry)?;
        print_human_report(&report);
        None
    };

    if let Some(mut text) = rendered {
        if let Some(out_path) = opts.out.as_deref() {
            text.push('\n');
            write_text_atomic(out_path, &text, Some(0o644), "coverage output")?;
        } else {
            println!("{text}");
        }
    }
    Ok(0)
}

struct CheckOpts {
    root: PathBuf,
    registry: PathBuf,
    deps: GateMode,
    purity: GateMode,
    policy: Option<PathBuf>,
    /// The gate directory (`--gate`, else `SPAWN_GATE_SCENARIOS`) whose
    /// scripts every backlog objective's check must name.
    gate: Option<PathBuf>,
    json: bool,
}

fn parse_check_opts(args: &[String]) -> Result<CheckOpts, String> {
    const CHECK_FLAGS: [&str; 6] = ["root", "registry", "deps", "purity", "policy", "gate"];
    let flags = crate::Flags::parse_with_switches(args, &["json"])?;
    if let Some(unknown) = flags.names().find(|name| !CHECK_FLAGS.contains(name)) {
        return Err(format!("unexpected flag --{unknown}"));
    }
    let root = flags.get("root").map_or_else(default_root, PathBuf::from);
    let registry = flags
        .get("registry")
        .map_or_else(|| default_registry_path(&root), PathBuf::from);
    let deps = parse_gate_mode("deps", flags.get("deps").as_deref())?;
    let purity = parse_gate_mode("purity", flags.get("purity").as_deref())?;
    let policy = flags.get("policy").map(PathBuf::from);
    let gate = flags.get("gate");
    let gate = gate.or_else(|| crate::config::env_value("SPAWN_GATE_SCENARIOS"));
    let gate = gate.map(PathBuf::from);
    if let Some(gate) = gate.as_deref().filter(|gate| !gate.is_dir()) {
        return Err(format!("gate {} is not a directory", gate.display()));
    }
    Ok(CheckOpts {
        root,
        registry,
        deps,
        purity,
        policy,
        gate,
        json: flags.switch("json"),
    })
}

fn load_optional_truth_policy(path: Option<&Path>) -> Result<TruthPolicy, String> {
    let Some(path) = path else {
        return Ok(TruthPolicy::default());
    };
    let raw = fs::read_to_string(path)
        .map_err(|error| format!("read truth policy {}: {error}", path.display()))?;
    serde_json::from_str(&raw)
        .map_err(|error| format!("parse truth policy {}: {error}", path.display()))
}

fn print_purity_summary(purity: &PurityReport, mode: GateMode) {
    println!(
        "semantic purity ({}) — errors={} warnings={} domain_direct_files={} glob_catch_all={} catch_all_bucket={} unrelated_directory_span={}",
        mode.as_str(),
        purity.counts.error,
        purity.counts.warn,
        purity
            .counts
            .by_code
            .get("domain_direct_files")
            .copied()
            .unwrap_or(0),
        purity
            .counts
            .by_code
            .get("glob_catch_all")
            .copied()
            .unwrap_or(0),
        purity
            .counts
            .by_code
            .get("catch_all_bucket")
            .copied()
            .unwrap_or(0),
        purity
            .counts
            .by_code
            .get("unrelated_directory_span")
            .copied()
            .unwrap_or(0),
    );
    for finding in &purity.findings {
        let samples = if finding.sample_paths.is_empty() {
            String::new()
        } else {
            format!(" [{}]", finding.sample_paths.join(", "))
        };
        println!(
            "  {} {:?} {}: {}{samples}",
            finding.code.as_str(),
            finding.severity,
            finding.feature_id,
            finding.detail
        );
    }
}

fn cmd_check(args: &[String]) -> Result<i32, String> {
    let opts = parse_check_opts(args)?;
    let registry = load_registry(&opts.registry)?;
    let inventory = collect_inventory(&opts.root, &registry.boundary)?;
    let report = scan_coverage(&registry, &inventory, now_ms());
    // A planned backlog the integrator could not contract, or whose checks
    // the gate (when given) cannot run, fails the check.
    let backlog = crate::objectives::backlog_problems(&opts.root, &registry, opts.gate.as_deref());
    for problem in &backlog {
        eprintln!("backlog: {problem}");
    }
    // Rule ①: root intent <-> capability `derives_from` continuity.
    let intent = spawn_core::feature_coverage::intent_problems(&registry);
    for problem in &intent {
        eprintln!("intent: {problem}");
    }
    let mut payload =
        serde_json::to_value(&report).map_err(|error| format!("serialize scan report: {error}"))?;
    if let (false, Some(obj)) = (intent.is_empty(), payload.as_object_mut()) {
        obj.insert("intent_problems".to_string(), json!(intent));
    }

    if opts.deps == GateMode::Off && opts.purity == GateMode::Off {
        if opts.json {
            let text = serde_json::to_string_pretty(&payload)
                .map_err(|error| format!("serialize scan report: {error}"))?;
            println!("{text}");
        } else {
            print_human_report(&report);
        }
        return Ok(i32::from(
            !report.is_clean() || !backlog.is_empty() || !intent.is_empty(),
        ));
    }

    let policy = load_optional_truth_policy(opts.policy.as_deref())?;
    let (graph, _) = build_code_graph_from_inventory(&opts.root, &registry.boundary, &inventory)?;
    let truth = (opts.deps != GateMode::Off)
        .then(|| feature_deps::truth(&graph, &registry, &policy, &utc_today()));
    let enforced: Vec<&Finding> = truth
        .as_ref()
        .map_or_else(Vec::new, feature_deps::enforced_truth_violations);
    let purity =
        (opts.purity != GateMode::Off).then(|| feature_deps::check_purity(&registry, Some(&graph)));

    if opts.json {
        if let Some(obj) = payload.as_object_mut() {
            if let Some(truth_report) = &truth {
                obj.insert("deps_mode".to_string(), json!(opts.deps.as_str()));
                obj.insert("deps_truth".to_string(), json!(truth_report));
                obj.insert("deps_enforced_violations".to_string(), json!(enforced));
            }
            if let Some(purity_report) = &purity {
                obj.insert("purity_mode".to_string(), json!(opts.purity.as_str()));
                // Mirror the `/api/features/truth` purity object: the
                // serialized report plus the derived `clean` verdict the
                // release gates assert on.
                let mut purity_json = serde_json::to_value(purity_report)
                    .map_err(|error| format!("serialize purity report: {error}"))?;
                if let Some(purity_object) = purity_json.as_object_mut() {
                    purity_object.insert("clean".to_string(), json!(purity_report.is_clean()));
                }
                obj.insert("purity".to_string(), purity_json);
            }
            // The same production dependency tree the `/api/features/truth`
            // payload carries, so release gates can assert the production
            // projection (and its excluded test edges) from `features check`.
            let production_tree =
                spawn_core::feature_deps::production_dependency_tree(&graph, &registry);
            obj.insert("production_tree".to_string(), json!(production_tree));
        }
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("serialize check report: {error}"))?;
        println!("{text}");
    } else {
        print_human_report(&report);
        if let Some(truth_report) = &truth {
            let by_code = &truth_report.counts.by_code;
            println!(
                "dependency truth ({}) — under_declared={} implied={} test_only={} ghost={} inverted={} unverifiable={} cycles={} waived={} enforced_violations={}",
                opts.deps.as_str(),
                by_code.get("under_declared").copied().unwrap_or(0),
                by_code.get("implied_only").copied().unwrap_or(0),
                by_code.get("test_only_undeclared").copied().unwrap_or(0),
                by_code.get("ghost").copied().unwrap_or(0),
                by_code.get("inverted").copied().unwrap_or(0),
                by_code.get("unverifiable").copied().unwrap_or(0),
                by_code.get("static_cycle").copied().unwrap_or(0),
                truth_report.counts.waived,
                enforced.len(),
            );
            let truth_json = json!(truth_report);
            print_findings(&truth_json, &|v| serde_json::from_value(v.clone()).ok());
        }
        if let Some(purity_report) = &purity {
            print_purity_summary(purity_report, opts.purity);
        }
    }

    let deps_fail = opts.deps == GateMode::Enforce && !enforced.is_empty();
    let purity_fail =
        opts.purity == GateMode::Enforce && purity.as_ref().is_some_and(|p| !p.is_clean());
    if !report.is_clean() || !backlog.is_empty() || !intent.is_empty() || deps_fail || purity_fail {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn cmd_associate(args: &[String]) -> Result<i32, String> {
    let mut root: Option<PathBuf> = None;
    let mut registry: Option<PathBuf> = None;
    let mut path: Option<String> = None;
    let mut features: Vec<String> = Vec::new();
    let mut json_out = false;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--root" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--root requires a directory path".to_string())?;
                root = Some(PathBuf::from(value));
            }
            "--registry" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--registry requires a file path".to_string())?;
                registry = Some(PathBuf::from(value));
            }
            "--path" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--path requires a repository-relative path".to_string())?;
                path = Some(value.clone());
            }
            "--feature" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--feature requires a feature id".to_string())?;
                features.push(value.clone());
            }
            "--json" => json_out = true,
            other => return Err(format!("unexpected argument {other:?}")),
        }
        idx += 1;
    }

    let path = path.ok_or_else(|| "spawn features associate requires --path <file>".to_string())?;
    if features.is_empty() {
        return Err("spawn features associate requires at least one --feature <id>".to_string());
    }
    let root = root.unwrap_or_else(default_root);
    let registry_path = registry.unwrap_or_else(|| default_registry_path(&root));
    let (update, report) = associate_and_save(&root, &registry_path, &path, &features)?;

    if json_out {
        let text = serde_json::to_string_pretty(&json!({
            "update": update,
            "counts": report.counts,
        }))
        .map_err(|error| format!("serialize associate output: {error}"))?;
        println!("{text}");
    } else {
        println!(
            "associated {} -> [{}] (added: [{}]; remaining wild files: {})",
            update.path,
            update.all_associated_features.join(", "),
            update.added_to_features.join(", "),
            report.counts.unassociated_wild,
        );
    }
    Ok(0)
}

fn print_human_report(report: &ScanReport) {
    let c = &report.counts;
    println!(
        "feature coverage ({}) — in_scope={} covered={} wild={} stale={} multi_feature={} excluded={} orphans={} invalid_relations={}",
        report.initiative_id,
        c.in_scope,
        c.covered,
        c.unassociated_wild,
        c.stale_references,
        c.multi_feature_files,
        c.explicit_exclusions,
        c.orphan_features,
        c.invalid_relations,
    );
    if !report.unassociated_files.is_empty() {
        println!(
            "unassociated (wild) files ({}):",
            report.unassociated_files.len()
        );
        for finding in &report.unassociated_files {
            println!("  - {} ({})", finding.path, finding.reason);
        }
    }
    if !report.stale_references.is_empty() {
        println!("stale references ({}):", report.stale_references.len());
        for stale in &report.stale_references {
            println!(
                "  - {} referenced by [{}]",
                stale.path,
                stale.referencing_features.join(", ")
            );
        }
    }
    if !report.consistency.is_clean() {
        for err in &report.consistency.duplicate_feature_ids {
            println!("  ! duplicate feature id: {err}");
        }
        for err in &report.consistency.dangling_relations {
            println!("  ! dangling relation: {err}");
        }
        for err in &report.consistency.self_links {
            println!("  ! self link: {err}");
        }
        for err in &report.consistency.cycle_errors {
            println!("  ! cycle: {err}");
        }
        for err in &report.consistency.orphan_features {
            println!("  ! orphan feature: {err}");
        }
        for err in &report.consistency.invalid_paths {
            println!("  ! invalid path: {err}");
        }
    }
}

/// The usage of `spawn features graph`.
const GRAPH_USAGE: &str = "usage: spawn features graph [--root <dir>] [--registry <file>] [--level file|unit|feature] [--from <id|path>] [--to <id|path>] [--feature <id>] [--json]";

/// The value flags `spawn features graph` takes (`--json` is a switch).
const GRAPH_FLAGS: [&str; 6] = ["root", "registry", "level", "from", "to", "feature"];

/// What `spawn features graph` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphLevel {
    /// File edges.
    File,
    /// Edges between package units, against their manifests.
    Unit,
    /// File edges projected onto the registry's features, with the
    /// dependency-truth findings.
    Feature,
}

impl GraphLevel {
    const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Unit => "unit",
            Self::Feature => "feature",
        }
    }
}

#[derive(Debug, Clone)]
struct GraphOpts {
    root: PathBuf,
    registry: PathBuf,
    level: GraphLevel,
    from: Option<String>,
    to: Option<String>,
    feature: Option<String>,
    json: bool,
}

fn parse_graph_opts(args: &[String]) -> Result<GraphOpts, String> {
    let flags = crate::Flags::parse_with_switches(args, &["json"])
        .map_err(|error| format!("{error}\n{GRAPH_USAGE}"))?;
    if let Some(unknown) = flags.names().find(|name| !GRAPH_FLAGS.contains(name)) {
        return Err(format!("unexpected flag --{unknown}\n{GRAPH_USAGE}"));
    }
    let level = match flags.get("level").as_deref() {
        None | Some("feature") => GraphLevel::Feature,
        Some("file") => GraphLevel::File,
        Some("unit") => GraphLevel::Unit,
        Some(other) => {
            return Err(format!(
                "--level {other:?} is not file, unit or feature\n{GRAPH_USAGE}"
            ));
        }
    };
    let root = flags.get("root").map_or_else(default_root, PathBuf::from);
    let registry = flags
        .get("registry")
        .map_or_else(|| default_registry_path(&root), PathBuf::from);
    Ok(GraphOpts {
        root,
        registry,
        level,
        from: flags.get("from"),
        to: flags.get("to"),
        feature: flags.get("feature"),
        json: flags.switch("json"),
    })
}

/// Today's UTC date, `YYYY-MM-DD`: when a waiver stops applying.
fn utc_today() -> String {
    let stamp = crate::backup::Stamp::at(now_ms()).text();
    format!("{}-{}-{}", &stamp[0..4], &stamp[4..6], &stamp[6..8])
}

/// The code graph of `root`'s in-scope files under `boundary`, and how
/// long building it took. Only the in-scope files
/// [`spawn_codegraph::wants`] accepts are read (Rust sources and
/// `Cargo.toml`; TypeScript / JavaScript sources and `package.json`,
/// `tsconfig*.json`, `jsconfig*.json`; Python `.py`/`.pyi` sources and
/// `pyproject.toml`; Go `.go` sources and `go.mod`), each at most
/// [`spawn_codegraph::MAX_SOURCE_BYTES`]; a file not read is listed as
/// `skipped`. Every in-scope path, read or not, is passed as the inventory
/// references may resolve to (assets, `.vue` files listed `unsupported`).
pub fn build_code_graph(
    root: &Path,
    boundary: &BoundaryPolicy,
) -> Result<(CodeGraph, u128), String> {
    let inventory = collect_inventory(root, boundary)?;
    build_code_graph_from_inventory(root, boundary, &inventory)
}

/// Build the workspace [`CodeGraph`] reusing an already-collected
/// inventory slice so callers do not walk and run `git ls-files` twice.
fn build_code_graph_from_inventory(
    root: &Path,
    boundary: &BoundaryPolicy,
    inventory: &[InventoryEntry],
) -> Result<(CodeGraph, u128), String> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("resolve project root {}: {error}", root.display()))?;
    let compiled_boundary = CompiledBoundary::new(boundary);
    let mut in_scope = BTreeSet::new();
    let mut wanted: Vec<String> = Vec::new();
    for entry in inventory {
        if entry.path.ends_with('/') || compiled_boundary.match_exclusion(&entry.path).is_some() {
            continue;
        }
        in_scope.insert(entry.path.clone());
        if spawn_codegraph::wants(&entry.path) {
            wanted.push(entry.path.clone());
        }
    }

    // Verify each unique parent directory's canonical path once instead of
    // calling `fs::canonicalize` for every single file.
    let mut parent_ok: std::collections::HashMap<PathBuf, bool> = std::collections::HashMap::new();
    for rel in &wanted {
        let full = canonical_root.join(rel);
        if let Some(parent) = full.parent()
            && !parent_ok.contains_key(parent)
        {
            let ok = fs::canonicalize(parent).ok().as_deref() == Some(parent);
            parent_ok.insert(parent.to_path_buf(), ok);
        }
    }

    let worker_count = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 8)
        .min(wanted.len().max(1));
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<(usize, Result<String, String>)> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let canonical_root = &canonical_root;
            let wanted = &wanted;
            let parent_ok = &parent_ok;
            let next_idx = &next_idx;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(rel) = wanted.get(idx) else {
                        break;
                    };
                    let res = read_source_with_parents(canonical_root, rel, Some(parent_ok));
                    local.push((idx, res));
                }
                local
            }));
        }
        let mut merged = Vec::with_capacity(wanted.len());
        for handle in handles {
            if let Ok(local) = handle.join() {
                merged.extend(local);
            }
        }
        merged
    });

    let mut sources = BTreeMap::new();
    let mut skipped = Vec::new();
    for (idx, res) in results {
        let rel = &wanted[idx];
        match res {
            Ok(text) => {
                sources.insert(rel.clone(), text);
            }
            Err(message) => skipped.push(Diagnostic {
                code: DiagnosticCode::Skipped,
                path: rel.clone(),
                line: None,
                message,
            }),
        }
    }
    let started = Instant::now();
    let mut graph = spawn_codegraph::build(&in_scope, &sources);
    let build_ms = started.elapsed().as_millis();
    graph.diagnostics.extend(skipped);
    graph.diagnostics.sort();
    Ok((graph, build_ms))
}

fn read_source_with_parents(
    canonical_root: &Path,
    rel: &str,
    verified_parents: Option<&std::collections::HashMap<PathBuf, bool>>,
) -> Result<String, String> {
    use std::io::Read;
    use std::os::fd::OwnedFd;

    use rustix::fs::{Mode, OFlags};

    let limit = spawn_codegraph::MAX_SOURCE_BYTES;
    let path = canonical_root.join(rel);
    let meta =
        fs::symlink_metadata(&path).map_err(|error| format!("not read ({})", error.kind()))?;
    if meta.file_type().is_symlink() {
        return Err("a symlink: not followed".to_string());
    }
    let parent_is_canonical = match (verified_parents, path.parent()) {
        (Some(map), Some(parent)) => map.get(parent).copied().unwrap_or(false),
        _ => fs::canonicalize(&path).ok().as_deref() == Some(path.as_path()),
    };
    if !parent_is_canonical {
        return Err("a directory on its path is a symlink: not followed".to_string());
    }
    let descriptor: OwnedFd = rustix::fs::open(
        &path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("not opened ({error}): not followed"))?;
    let file = File::from(descriptor);
    let opened = file
        .metadata()
        .map_err(|error| format!("not read ({})", error.kind()))?;
    if !opened.is_file() {
        return Err("not a regular file".to_string());
    }
    let over = |bytes: u64| format!("{bytes} bytes, over the {limit} byte limit");
    if opened.len() > limit {
        return Err(over(opened.len()));
    }
    let capacity = usize::try_from(opened.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("not read ({})", error.kind()))?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read > limit {
        return Err(over(read));
    }
    String::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())
}

/// The numbers of a code graph. No wall-clock figure: two runs on an
/// unchanged tree print the same bytes.
fn graph_summary(graph: &CodeGraph) -> Value {
    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_scope: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_precision: BTreeMap<&str, usize> = BTreeMap::new();
    let mut languages: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for info in graph.files.values() {
        languages.entry(info.language.as_str()).or_default().0 += 1;
    }
    for edge in &graph.edges {
        *by_kind.entry(edge.kind.as_str()).or_default() += 1;
        *by_scope.entry(edge.scope.as_str()).or_default() += 1;
        *by_precision.entry(edge.precision.as_str()).or_default() += 1;
        if let Some(info) = graph.files.get(&edge.from) {
            languages.entry(info.language.as_str()).or_default().1 += 1;
        }
    }
    let mut diagnostic_counts: BTreeMap<String, usize> = BTreeMap::new();
    for diagnostic in &graph.diagnostics {
        let code = serde_json::to_value(diagnostic.code)
            .ok()
            .and_then(|code| code.as_str().map(str::to_string))
            .unwrap_or_default();
        *diagnostic_counts.entry(code).or_default() += 1;
    }
    let structural = graph
        .edges
        .iter()
        .filter(|edge| edge.kind.is_structural())
        .count();
    json!({
        "files_analyzed": graph.files.len(),
        "files_parsed": graph.files.values().filter(|info| info.parsed).count(),
        "edges": graph.edges.len(),
        "structural_edges": structural,
        "dependency_edges": graph.edges.len() - structural,
        "external_imports": graph.external_imports,
        "unresolved": diagnostic_counts.get("unresolved").copied().unwrap_or(0),
        "unresolved_items": diagnostic_counts.get("unresolved_item").copied().unwrap_or(0),
        "reexport_too_deep": diagnostic_counts.get("reexport_too_deep").copied().unwrap_or(0),
        // Edges to a module whose macro call only mentions the name.
        "macro_guesses": by_precision.get("macro").copied().unwrap_or(0),
        "by_kind": by_kind,
        "by_scope": by_scope,
        "by_precision": by_precision,
        "languages": languages
            .iter()
            .map(|(language, (files, edges))| (*language, json!({ "files": files, "edges": edges })))
            .collect::<BTreeMap<_, _>>(),
        "units": graph.units,
        "diagnostic_counts": diagnostic_counts,
        "diagnostics": graph.diagnostics,
        "limits": spawn_codegraph::LIMITS,
    })
}

/// Whether one end of an edge matches a `--from` / `--to` value: a feature
/// id (any of `owners` in its subtree), else a path or a directory prefix.
fn end_matches(
    spec: Option<&str>,
    owners: &BTreeSet<String>,
    path: &str,
    index: Option<&FeatureIndex>,
) -> bool {
    let Some(spec) = spec else {
        return true;
    };
    if let Some(index) = index
        && index.contains(spec)
    {
        let subtree = index.subtree(spec);
        return owners.iter().any(|owner| subtree.contains(owner));
    }
    let spec = spec.trim_end_matches('/');
    path == spec || path.starts_with(&format!("{spec}/"))
}

/// One line for a file edge: `from:line -> to (kind, scope[, via X])`.
fn edge_line(edge: &FileEdge) -> String {
    let via = edge
        .via
        .as_deref()
        .map_or_else(String::new, |via| format!(", via {via}"));
    format!(
        "{}:{} -> {} ({}, {}{via})",
        edge.from,
        edge.line,
        edge.to,
        edge.kind.as_str(),
        edge.scope.as_str()
    )
}

/// The feature level: feature edges and findings, filtered by `--from`,
/// `--to` and `--feature`.
struct FeatureView {
    edges: Vec<FeatureEdge>,
    truth: TruthReport,
}

fn feature_view(opts: &GraphOpts, graph: &CodeGraph, registry: &FeatureRegistry) -> FeatureView {
    let index = FeatureIndex::new(registry);
    let projected = feature_deps::project(graph, registry);
    let mut truth = feature_deps::truth(graph, registry, &TruthPolicy::default(), &utc_today());
    let focus = opts.feature.as_ref().map(|id| index.subtree(id));
    let touches = |ids: &[&Vec<String>]| {
        focus.as_ref().is_none_or(|focus| {
            ids.iter()
                .any(|side| side.iter().any(|id| focus.contains(id)))
        })
    };
    let mut edges = Vec::new();
    for mut edge in projected.edges {
        if !touches(&[&edge.from_any_of, &edge.to_any_of]) {
            continue;
        }
        let from_owners: BTreeSet<String> = edge.from_any_of.iter().cloned().collect();
        let to_owners: BTreeSet<String> = edge.to_any_of.iter().cloned().collect();
        edge.evidence.retain(|file_edge| {
            end_matches(
                opts.from.as_deref(),
                &from_owners,
                &file_edge.from,
                Some(&index),
            ) && end_matches(opts.to.as_deref(), &to_owners, &file_edge.to, Some(&index))
        });
        if !edge.evidence.is_empty() {
            edges.push(edge);
        }
    }
    truth
        .findings
        .retain(|finding| touches(&[&finding.from_any_of, &finding.to_any_of, &finding.features]));
    // The counts describe the findings shown.
    truth.counts = TruthCounts::of(&truth.findings);
    FeatureView { edges, truth }
}

/// Edges between package units, each with whether the source unit's
/// manifest declares the target.
fn unit_edges(graph: &CodeGraph) -> Vec<Value> {
    let declared: BTreeMap<&str, &Vec<String>> = graph
        .units
        .iter()
        .map(|unit| (unit.id.as_str(), &unit.declared_units))
        .collect();
    let unit_of = |path: &str| graph.files.get(path).and_then(|info| info.unit.as_deref());
    let mut counts: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
    for edge in graph.edges.iter().filter(|edge| !edge.kind.is_structural()) {
        let (Some(from), Some(to)) = (unit_of(&edge.from), unit_of(&edge.to)) else {
            continue;
        };
        if from != to {
            let count = counts.entry((from, to)).or_default();
            count.0 += 1;
            if edge.scope == Scope::Prod {
                count.1 += 1;
            }
        }
    }
    counts
        .into_iter()
        .map(|((from, to), (edges, prod_edges))| {
            json!({
                "from": from,
                "to": to,
                "edges": edges,
                "prod_edges": prod_edges,
                "declared": declared.get(from).is_some_and(|units| units.iter().any(|unit| unit == to)),
            })
        })
        .collect()
}

/// The registry `graph` reads: required at the feature level, optional
/// (for its boundary and owners) at the file and unit levels.
fn graph_registry(opts: &GraphOpts) -> Result<Option<FeatureRegistry>, String> {
    if opts.level == GraphLevel::Feature || opts.registry.exists() {
        load_registry(&opts.registry).map(Some)
    } else {
        Ok(None)
    }
}

/// The boundary when no registry gives one: the generic boundary named
/// after the root directory.
fn generic_boundary(root: &Path) -> BoundaryPolicy {
    let name = fs::canonicalize(root)
        .ok()
        .and_then(|real| {
            real.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "project".to_string());
    BoundaryPolicy::default_generic_boundary(&name)
}

/// The JSON `spawn features graph --json` prints, and how long building
/// the graph took (shown only by the human form).
fn graph_payload(opts: &GraphOpts) -> Result<(Value, u128), String> {
    let registry = graph_registry(opts)?;
    if let Some(feature) = &opts.feature {
        let Some(registry) = &registry else {
            return Err(format!(
                "--feature {feature} needs a registry; {} does not exist",
                opts.registry.display()
            ));
        };
        if !FeatureIndex::new(registry).contains(feature) {
            return Err(format!(
                "--feature {feature:?} names no feature of {}",
                opts.registry.display()
            ));
        }
    }
    let boundary = registry
        .as_ref()
        .map_or_else(|| generic_boundary(&opts.root), |r| r.boundary.clone());
    let (graph, build_ms) = build_code_graph(&opts.root, &boundary)?;
    let mut payload = json!({
        "schema_version": 1,
        "root": opts.root.display().to_string(),
        "registry_path": registry.as_ref().map(|_| opts.registry.display().to_string()),
        "level": opts.level.as_str(),
        "feature": opts.feature,
        "graph": graph_summary(&graph),
    });
    let Some(object) = payload.as_object_mut() else {
        return Ok((payload, build_ms));
    };
    match opts.level {
        GraphLevel::File => {
            let index = registry.as_ref().map(FeatureIndex::new);
            let owners = |path: &str| {
                index
                    .as_ref()
                    .map(|index| index.owners(path))
                    .unwrap_or_default()
            };
            let edges: Vec<&FileEdge> = graph
                .edges
                .iter()
                .filter(|edge| {
                    end_matches(
                        opts.from.as_deref(),
                        &owners(&edge.from),
                        &edge.from,
                        index.as_ref(),
                    ) && end_matches(
                        opts.to.as_deref(),
                        &owners(&edge.to),
                        &edge.to,
                        index.as_ref(),
                    )
                })
                .collect();
            object.insert("edges".to_string(), json!(edges));
        }
        GraphLevel::Unit => {
            object.insert("unit_edges".to_string(), json!(unit_edges(&graph)));
        }
        GraphLevel::Feature => {
            let registry =
                registry.ok_or_else(|| "the feature level needs a registry".to_string())?;
            let view = feature_view(opts, &graph, &registry);
            let projection = feature_deps::project(&graph, &registry).summary;
            object.insert("projection".to_string(), json!(projection));
            object.insert(
                "feature_edges".to_string(),
                json!(
                    view.edges
                        .iter()
                        .map(|edge| json!({
                            "from_any_of": edge.from_any_of,
                            "to_any_of": edge.to_any_of,
                            "status": edge.status,
                            "prod_edges": edge.prod_edges,
                            "other_edges": edge.other_edges,
                            "evidence_total": edge.evidence.len(),
                            "evidence": edge.evidence,
                        }))
                        .collect::<Vec<_>>()
                ),
            );
            object.insert("truth".to_string(), json!(view.truth));
            object.insert("mode".to_string(), json!("report"));
        }
    }
    Ok((payload, build_ms))
}

/// `spawn features graph`: read-only. The code graph of the project's
/// in-scope Rust, TypeScript and JavaScript files, at file, unit or feature level, and why the tool
/// says one feature depends on another, down to `file:line`.
fn cmd_graph(args: &[String]) -> Result<i32, String> {
    let opts = parse_graph_opts(args)?;
    let (payload, build_ms) = graph_payload(&opts)?;
    if opts.json {
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("serialize graph: {error}"))?;
        println!("{text}");
    } else {
        print_graph_human(&opts, &payload, build_ms);
    }
    Ok(0)
}

const PLAN_WAVES_USAGE: &str =
    "usage: spawn features plan-waves [--root <dir>] [--registry <file>] [--json]";

fn dag_metrics_for_production_tree(
    registry: &FeatureRegistry,
    tree: &feature_deps::ProductionDependencyTree,
) -> (Option<usize>, Option<usize>) {
    use spawn_core::coord::dag::{
        DAG_SCHEMA_VERSION, DagBudget, DagPlan, MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES,
        MAX_DAG_REWORK, NodeKind, NodeSpec, plan_waves,
    };
    use spawn_core::id::CommitId;

    if !tree.cycle_nodes.is_empty()
        || registry.features.is_empty()
        || registry.features.len() + 1 > MAX_DAG_NODES
    {
        return (None, None);
    }
    let Ok(base_commit) = CommitId::new("0000000000000000000000000000000000000000") else {
        return (None, None);
    };
    let mut deps_map: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for edge in &tree.edges {
        deps_map
            .entry(edge.from.as_str())
            .or_default()
            .push(edge.to.clone());
    }
    let feature_nodes: Vec<NodeSpec> = registry
        .features
        .iter()
        .map(|feat| NodeSpec {
            id: feat.id.clone(),
            parent: Some("feature-root".to_string()),
            layer: 1,
            kind: NodeKind::LeafUnit,
            depends_on: deps_map.remove(feat.id.as_str()).unwrap_or_default(),
            leases: Vec::new(),
            base_commit: base_commit.clone(),
        })
        .collect();
    let mut nodes = vec![NodeSpec {
        id: "feature-root".to_string(),
        parent: None,
        layer: 0,
        kind: NodeKind::ContractRoot,
        depends_on: Vec::new(),
        leases: Vec::new(),
        base_commit: base_commit.clone(),
    }];
    if feature_nodes.len() <= MAX_DAG_FANOUT {
        nodes.extend(feature_nodes);
    } else {
        let shard_count = feature_nodes.len().div_ceil(MAX_DAG_FANOUT);
        if 1 + shard_count + feature_nodes.len() > MAX_DAG_NODES {
            return (None, None);
        }
        for (idx, chunk) in feature_nodes.chunks(MAX_DAG_FANOUT).enumerate() {
            let shard_id = format!("shard-{idx:03}");
            nodes.push(NodeSpec {
                id: shard_id.clone(),
                parent: Some("feature-root".to_string()),
                layer: 1,
                kind: NodeKind::DomainCore,
                depends_on: Vec::new(),
                leases: Vec::new(),
                base_commit: base_commit.clone(),
            });
            for mut node in chunk.iter().cloned() {
                node.parent = Some(shard_id.clone());
                node.layer = 2;
                nodes.push(node);
            }
        }
    }
    let plan = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_string(),
        plan_id: "feature-map-waves".to_string(),
        root_base: base_commit,
        budget: DagBudget {
            max_depth: MAX_DAG_DEPTH,
            max_fanout: MAX_DAG_FANOUT,
            max_nodes: MAX_DAG_NODES,
            max_rework: MAX_DAG_REWORK,
        },
        nodes,
    };
    match plan_waves(&plan) {
        Ok(schedule) => (Some(schedule.wave_count), Some(schedule.critical_path_len)),
        Err(_) => (None, None),
    }
}

/// `spawn features plan-waves`: compute bottom-up verification waves over
/// `ProductionOnly` feature dependencies (excluding all test-only edges).
fn cmd_plan_waves(args: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse_with_switches(args, &["json"])
        .map_err(|error| format!("{error}\n{PLAN_WAVES_USAGE}"))?;
    if let Some(unknown) = flags
        .names()
        .find(|name| !["root", "registry"].contains(name))
    {
        return Err(format!("unexpected flag --{unknown}\n{PLAN_WAVES_USAGE}"));
    }
    let root = flags.get("root").map_or_else(default_root, PathBuf::from);
    let registry_path = flags
        .get("registry")
        .map_or_else(|| default_registry_path(&root), PathBuf::from);
    let json_out = flags.switch("json");
    let registry = load_registry(&registry_path)?;
    let (code_graph, _) = build_code_graph(&root, &registry.boundary)?;
    let tree = feature_deps::production_dependency_tree(&code_graph, &registry);
    let (dag_wave_count, dag_critical_path_len) = dag_metrics_for_production_tree(&registry, &tree);

    let payload = json!({
        "schema_version": 1,
        "project": registry.boundary.project_name,
        "root": root.display().to_string(),
        "registry_path": registry_path.display().to_string(),
        "feature_count": registry.features.len(),
        "excluded_test_edges": tree.excluded_test_edges,
        "production_edges": tree.edges,
        "waves": tree.waves,
        "cycle_nodes": tree.cycle_nodes,
        "dag_wave_count": dag_wave_count,
        "dag_critical_path_len": dag_critical_path_len,
    });
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
    } else {
        println!(
            "production feature waves ({}) — features={} prod_edges={} excluded_test_edges={} waves={} cycles={}",
            registry.boundary.project_name,
            registry.features.len(),
            tree.edges.len(),
            tree.excluded_test_edges,
            tree.waves.len(),
            tree.cycle_nodes.len(),
        );
        for (idx, wave) in tree.waves.iter().enumerate() {
            println!("  wave {idx}: {}", wave.join(", "));
        }
    }
    Ok(0)
}

fn count(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

fn print_graph_human(opts: &GraphOpts, payload: &Value, build_ms: u128) {
    let graph = &payload["graph"];
    println!(
        "code graph ({}) — files={} parsed={} edges={} dependency={} structural={} units={} external_imports={} unresolved={} unresolved_items={} macro_guesses={} diagnostics={} build_ms={build_ms}",
        opts.level.as_str(),
        count(graph, "files_analyzed"),
        count(graph, "files_parsed"),
        count(graph, "edges"),
        count(graph, "dependency_edges"),
        count(graph, "structural_edges"),
        graph["units"].as_array().map_or(0, Vec::len),
        count(graph, "external_imports"),
        count(graph, "unresolved"),
        count(graph, "unresolved_items"),
        count(graph, "macro_guesses"),
        graph["diagnostics"].as_array().map_or(0, Vec::len),
    );
    let focused = opts.from.is_some() || opts.to.is_some() || opts.feature.is_some();
    let parse_edge = |value: &Value| serde_json::from_value::<FileEdge>(value.clone()).ok();
    match opts.level {
        GraphLevel::File => {
            for edge in payload["edges"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(parse_edge)
            {
                println!("  {}", edge_line(&edge));
            }
        }
        GraphLevel::Unit => {
            for edge in payload["unit_edges"].as_array().into_iter().flatten() {
                println!(
                    "  {} -> {} edges={} prod={} [{}]",
                    edge["from"].as_str().unwrap_or(""),
                    edge["to"].as_str().unwrap_or(""),
                    count(edge, "edges"),
                    count(edge, "prod_edges"),
                    if edge["declared"].as_bool() == Some(true) {
                        "declared"
                    } else {
                        "undeclared"
                    }
                );
            }
        }
        GraphLevel::Feature => print_feature_level(payload, focused, parse_edge),
    }
}

fn print_feature_level(
    payload: &Value,
    focused: bool,
    parse_edge: impl Fn(&Value) -> Option<FileEdge>,
) {
    let projection = &payload["projection"];
    println!(
        "projection — internal={} hierarchy={} unowned={} declared={} implied={} undeclared={}",
        count(projection, "internal"),
        count(projection, "hierarchy"),
        count(projection, "unowned"),
        count(projection, "declared"),
        count(projection, "implied"),
        count(projection, "undeclared"),
    );
    let edges = payload["feature_edges"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    println!("feature edges ({}):", edges.len());
    let ids = id_list;
    for edge in &edges {
        println!(
            "  {} -> {} [{}] prod={} other={}",
            ids(&edge["from_any_of"]),
            ids(&edge["to_any_of"]),
            edge["status"].as_str().unwrap_or(""),
            count(edge, "prod_edges"),
            count(edge, "other_edges"),
        );
        let evidence: Vec<FileEdge> = edge["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(&parse_edge)
            .collect();
        let shown = if focused { evidence.len() } else { 3 };
        for file_edge in evidence.iter().take(shown) {
            println!("      {}", edge_line(file_edge));
        }
        if evidence.len() > shown {
            println!(
                "      ... {} more: spawn features graph --from {} --to {}",
                evidence.len() - shown,
                edge["from_any_of"][0].as_str().unwrap_or(""),
                edge["to_any_of"][0].as_str().unwrap_or("")
            );
        }
    }
    let truth = &payload["truth"];
    let by_code = &truth["counts"]["by_code"];
    let roles = count(by_code, "kernel_leak") + count(by_code, "entrypoint_imported");
    println!(
        "dependency truth (report) — under_declared={} implied={} test_only={} ghost={} inverted={} unverifiable={} cycles={} roles={} waived={}",
        count(by_code, "under_declared"),
        count(by_code, "implied_only"),
        count(by_code, "test_only_undeclared"),
        count(by_code, "ghost"),
        count(by_code, "inverted"),
        count(by_code, "unverifiable"),
        count(by_code, "static_cycle"),
        roles,
        count(&truth["counts"], "waived"),
    );
    print_findings(truth, &parse_edge);
}

/// `a|b|c` for a JSON list of ids.
fn id_list(value: &Value) -> String {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("|")
}

/// One line per finding, with its first evidence edge and, on a cycle, how
/// many undeclarable pairs it keeps out of `under_declared`.
fn print_findings(truth: &Value, parse_edge: &impl Fn(&Value) -> Option<FileEdge>) {
    let ids = id_list;
    for finding in truth["findings"].as_array().into_iter().flatten() {
        let names = if finding["features"]
            .as_array()
            .is_some_and(|f| !f.is_empty())
        {
            ids(&finding["features"])
        } else {
            format!(
                "{} -> {}",
                ids(&finding["from_any_of"]),
                ids(&finding["to_any_of"])
            )
        };
        let first = finding["evidence"]
            .as_array()
            .and_then(|evidence| evidence.first())
            .and_then(&parse_edge)
            .map_or_else(String::new, |edge| format!(": {}", edge_line(&edge)));
        let suppressed = &finding["suppressed"];
        let first = if suppressed.is_object() {
            format!(
                "{first} [suppressed {} undeclarable pairs, {} file edges]",
                count(suppressed, "total"),
                count(suppressed, "file_edges")
            )
        } else {
            first
        };
        println!(
            "  {} {} {}{first} (edges={})",
            finding["severity"].as_str().unwrap_or(""),
            finding["code"].as_str().unwrap_or(""),
            names,
            count(finding, "evidence_total"),
        );
    }
}

const CATCHALL_WORDS: [&str; 12] = [
    "misc",
    "miscellaneous",
    "other",
    "others",
    "catchall",
    "unclassified",
    "uncategorized",
    "unsorted",
    "leftover",
    "leftovers",
    "everything",
    "grabbag",
];

const COMPANION_DIRS: [&str; 12] = [
    "docs", "doc", "tests", "test", "rsi", "deploy", "scripts", "evals", "examples", "benches",
    "fixtures", ".github",
];

fn slugify_safe_token(raw: &str, fallback: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if CATCHALL_WORDS.contains(&lower.as_str()) {
            parts.push("component".to_string());
        } else {
            parts.push(lower);
        }
    }
    if parts.is_empty() {
        fallback.to_string()
    } else {
        parts.join("-")
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn repo_relative_if_inside(
    canonical_root: &Path,
    target: &Path,
    boundary: &BoundaryPolicy,
) -> Option<String> {
    let real_target = real_registry_path(target);
    let rel = real_target.strip_prefix(canonical_root).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let norm = normalize_repo_path(&rel_str).ok()?;
    match_exclusion(boundary, &norm).is_none().then_some(norm)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    DryRun,
    Apply { force: bool },
}

impl WriteMode {
    const fn is_apply(self) -> bool {
        matches!(self, Self::Apply { .. })
    }

    const fn is_force(self) -> bool {
        matches!(self, Self::Apply { force: true })
    }
}

struct GenerateOpts {
    root: PathBuf,
    registry: PathBuf,
    mode: WriteMode,
    json: bool,
}

fn parse_generate_opts(args: &[String]) -> Result<GenerateOpts, String> {
    const GEN_FLAGS: [&str; 2] = ["root", "registry"];
    let flags = crate::Flags::parse_with_switches(args, &["apply", "force", "json"])?;
    if let Some(unknown) = flags.names().find(|name| !GEN_FLAGS.contains(name)) {
        return Err(format!("unexpected flag --{unknown}"));
    }
    let root = flags.get("root").map_or_else(default_root, PathBuf::from);
    let registry = flags
        .get("registry")
        .map_or_else(|| default_registry_path(&root), PathBuf::from);
    let mode = if flags.switch("apply") {
        WriteMode::Apply {
            force: flags.switch("force"),
        }
    } else {
        WriteMode::DryRun
    };
    Ok(GenerateOpts {
        root,
        registry,
        mode,
        json: flags.switch("json"),
    })
}

struct GenCluster {
    id_seed: String,
    title: String,
    summary: String,
    files: BTreeSet<String>,
}

fn unit_id_seed_and_title(unit_id: &str) -> (String, String) {
    let raw = unit_id
        .strip_prefix("cargo:")
        .or_else(|| unit_id.strip_prefix("npm:"))
        .or_else(|| unit_id.strip_prefix("py:"))
        .or_else(|| unit_id.strip_prefix("go:"))
        .unwrap_or(unit_id);
    let clean = raw.trim_start_matches('@').replace('/', "-");
    let seed = slugify_safe_token(&clean, "unit");
    let title = format!("{clean} component");
    (seed, title)
}

fn assign_remaining_file_cluster(
    path: &str,
    src_subdirs: &BTreeSet<String>,
    root_unit_key: Option<&str>,
    clusters: &mut BTreeMap<String, GenCluster>,
) {
    if let Some(rest) = path.strip_prefix("src/")
        && src_subdirs.len() >= 2
        && let Some((sub, _)) = rest.split_once('/')
    {
        let key = format!("src:{sub}");
        let seed = slugify_safe_token(sub, "module");
        clusters
            .entry(key)
            .or_insert_with(|| GenCluster {
                id_seed: seed,
                title: format!("{sub} module"),
                summary: format!("Module capabilities under src/{sub}/."),
                files: BTreeSet::new(),
            })
            .files
            .insert(path.to_string());
        return;
    }

    if !path.contains('/') {
        if src_subdirs.len() < 2
            && let Some(root_key) = root_unit_key
            && let Some(cluster) = clusters.get_mut(root_key)
        {
            cluster.files.insert(path.to_string());
            return;
        }
        clusters
            .entry("root:workspace".to_string())
            .or_insert_with(|| GenCluster {
                id_seed: "workspace-config".to_string(),
                title: "Workspace configuration".to_string(),
                summary: "Repository root manifests, build configuration, and top-level docs."
                    .to_string(),
                files: BTreeSet::new(),
            })
            .files
            .insert(path.to_string());
        return;
    }

    let (top, tail) = path.split_once('/').expect("checked contains('/')");
    let container = matches!(
        top,
        "crates" | "packages" | "apps" | "services" | "libs" | "modules" | "scripts"
    );
    let (key, seed, title, summary) = if container && let Some((sub, _)) = tail.split_once('/') {
        let seed = slugify_safe_token(&format!("{top}-{sub}"), "module");
        (
            format!("dir:{top}/{sub}"),
            seed,
            format!("{top}/{sub} module"),
            format!("Files and automation under {top}/{sub}/."),
        )
    } else {
        let label = if top == "docs" { "documentation" } else { top };
        let seed = slugify_safe_token(label, "module");
        (
            format!("dir:{top}"),
            seed,
            format!("{top} module"),
            format!("Cohesive files under {top}/."),
        )
    };
    clusters
        .entry(key)
        .or_insert_with(|| GenCluster {
            id_seed: seed,
            title,
            summary,
            files: BTreeSet::new(),
        })
        .files
        .insert(path.to_string());
}

fn attach_affinity_files(
    unassigned: Vec<String>,
    graph: &CodeGraph,
    clusters: &mut BTreeMap<String, GenCluster>,
    file_to_cluster: &mut BTreeMap<String, String>,
) -> Vec<String> {
    let mut still_unassigned = Vec::new();
    for path in unassigned {
        let mut affinity: BTreeMap<String, usize> = BTreeMap::new();
        for edge in &graph.edges {
            let neighbor = if edge.from == path {
                &edge.to
            } else if edge.to == path {
                &edge.from
            } else {
                continue;
            };
            if let Some(key) = file_to_cluster.get(neighbor) {
                let w = if edge.scope == Scope::Prod { 3 } else { 1 };
                *affinity.entry(key.clone()).or_default() += w;
            }
        }
        let top_dir = path.split_once('/').map(|(top, _)| top);
        let is_companion_or_root = top_dir.is_none_or(|d| COMPANION_DIRS.contains(&d));
        let chosen = affinity
            .into_iter()
            .filter(|(key, _)| {
                is_companion_or_root
                    || clusters.get(key).is_some_and(|c| {
                        let existing_top: BTreeSet<&str> = c
                            .files
                            .iter()
                            .filter_map(|f| f.split_once('/').map(|(t, _)| t))
                            .collect();
                        top_dir.is_none_or(|t| existing_top.contains(t) || existing_top.len() < 2)
                    })
            })
            .max_by(|(k1, s1), (k2, s2)| s1.cmp(s2).then_with(|| k2.cmp(k1)))
            .map(|(k, _)| k);

        if let Some(key) = chosen
            && let Some(cluster) = clusters.get_mut(&key)
        {
            cluster.files.insert(path.clone());
            file_to_cluster.insert(path, key);
        } else {
            still_unassigned.push(path);
        }
    }
    still_unassigned
}

fn cluster_files_for_generate(in_scope: &BTreeSet<String>, graph: &CodeGraph) -> Vec<GenCluster> {
    let mut clusters: BTreeMap<String, GenCluster> = BTreeMap::new();
    let mut non_root_units: Vec<&spawn_core::feature_deps::Unit> =
        graph.units.iter().filter(|u| !u.root.is_empty()).collect();
    non_root_units.sort_by(|a, b| {
        Reverse(a.root.len())
            .cmp(&Reverse(b.root.len()))
            .then_with(|| a.root.cmp(&b.root))
    });

    let root_unit = graph.units.iter().find(|u| u.root.is_empty());
    let src_subdirs: BTreeSet<String> = in_scope
        .iter()
        .filter_map(|p| {
            p.strip_prefix("src/")
                .and_then(|rest| rest.split_once('/'))
                .map(|(sub, _)| sub.to_string())
        })
        .collect();

    let root_unit_key = root_unit.map(|u| format!("unit:{}", u.id));
    if let (Some(ru), Some(key)) = (root_unit, root_unit_key.as_deref()) {
        let (seed, title) = unit_id_seed_and_title(&ru.id);
        clusters.insert(
            key.to_string(),
            GenCluster {
                id_seed: seed,
                title,
                summary: format!("Code unit {}.", ru.id),
                files: BTreeSet::new(),
            },
        );
    }

    let mut file_to_cluster: BTreeMap<String, String> = BTreeMap::new();
    let mut unassigned: Vec<String> = Vec::new();
    for path in in_scope {
        if let Some(unit) = non_root_units
            .iter()
            .find(|u| path == &u.root || path.starts_with(&format!("{}/", u.root)))
        {
            let key = format!("unit:{}", unit.id);
            let (seed, title) = unit_id_seed_and_title(&unit.id);
            clusters
                .entry(key.clone())
                .or_insert_with(|| GenCluster {
                    id_seed: seed,
                    title,
                    summary: format!("Code unit {} ({}/).", unit.id, unit.root),
                    files: BTreeSet::new(),
                })
                .files
                .insert(path.clone());
            file_to_cluster.insert(path.clone(), key);
        } else if let Some(info) = graph.files.get(path)
            && info.unit.as_deref() == root_unit.map(|u| u.id.as_str())
            && !(path.starts_with("src/") && src_subdirs.len() >= 2)
            && let Some(key) = root_unit_key.as_deref()
        {
            clusters
                .get_mut(key)
                .expect("root unit cluster")
                .files
                .insert(path.clone());
            file_to_cluster.insert(path.clone(), key.to_string());
        } else {
            unassigned.push(path.clone());
        }
    }

    let still_unassigned =
        attach_affinity_files(unassigned, graph, &mut clusters, &mut file_to_cluster);
    for path in still_unassigned {
        assign_remaining_file_cluster(&path, &src_subdirs, root_unit_key.as_deref(), &mut clusters);
    }

    clusters
        .into_values()
        .filter(|cluster| !cluster.files.is_empty())
        .collect()
}

fn reaches_in_adj(start: &str, goal: &str, adj: &BTreeMap<String, BTreeSet<String>>) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([start]);
    while let Some(cur) = queue.pop_front() {
        if cur == goal {
            return true;
        }
        if let Some(neighbors) = adj.get(cur) {
            for next in neighbors {
                if seen.insert(next.as_str()) {
                    queue.push_back(next.as_str());
                }
            }
        }
    }
    false
}

fn infer_acyclic_depends(graph: &CodeGraph, registry: &mut FeatureRegistry) {
    let projected = feature_deps::project(graph, registry);
    let mut candidates: Vec<(usize, String, String)> = projected
        .edges
        .into_iter()
        .filter_map(|edge| {
            let ([from], [to]) = (edge.from_any_of.as_slice(), edge.to_any_of.as_slice()) else {
                return None;
            };
            (edge.prod_edges > 0 && from != to).then(|| (edge.prod_edges, from.clone(), to.clone()))
        })
        .collect();
    candidates.sort_by(|a, b| {
        Reverse(a.0)
            .cmp(&Reverse(b.0))
            .then_with(|| (&a.1, &a.2).cmp(&(&b.1, &b.2)))
    });

    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut depends_for: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (_, from, to) in candidates {
        if !reaches_in_adj(&to, &from, &adj) {
            adj.entry(from.clone()).or_default().insert(to.clone());
            depends_for.entry(from).or_default().insert(to);
        }
    }

    for node in &mut registry.features {
        if let Some(targets) = depends_for.get(&node.id) {
            node.relations = targets
                .iter()
                .map(|target| FeatureRelation {
                    kind: RelationKind::DependsOn,
                    target: target.clone(),
                    note: None,
                })
                .collect();
        }
    }
}

fn build_generated_registry(
    root: &Path,
    registry_path: &Path,
    include_registry_file: bool,
) -> Result<(FeatureRegistry, CodeGraph), String> {
    let boundary = generic_boundary(root);
    let initiative_id = slugify_safe_token(&boundary.project_name, "project");
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("resolve project root {}: {error}", root.display()))?;
    let inventory = collect_inventory(root, &boundary)?;
    let (graph, _) = build_code_graph_from_inventory(root, &boundary, &inventory)?;

    let mut in_scope: BTreeSet<String> = inventory
        .iter()
        .filter(|e| !e.path.ends_with('/') && match_exclusion(&boundary, &e.path).is_none())
        .filter_map(|e| normalize_repo_path(&e.path).ok())
        .collect();
    if include_registry_file
        && let Some(rel_reg) = repo_relative_if_inside(&canonical_root, registry_path, &boundary)
    {
        in_scope.insert(rel_reg);
    }

    let domain_id = format!("domain-{initiative_id}");
    let mut used_ids: BTreeSet<String> = BTreeSet::from([domain_id.clone()]);
    let clusters = cluster_files_for_generate(&in_scope, &graph);

    let mut features = vec![FeatureNode {
        id: domain_id.clone(),
        title: format!("{} domain", boundary.project_name),
        kind: FeatureKind::Domain,
        parent: None,
        summary: format!(
            "Top-level domain organizing {} capabilities.",
            boundary.project_name
        ),
        status_note: None,
        files: Vec::new(),
        relations: Vec::new(),
        provenance: FeatureProvenance::default(),
    }];

    let mut capabilities: Vec<FeatureNode> = Vec::with_capacity(clusters.len());
    for cluster in clusters {
        let base_id = format!("cap-{}", cluster.id_seed);
        let mut id = base_id.clone();
        let mut suffix = 2usize;
        while !used_ids.insert(id.clone()) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        capabilities.push(FeatureNode {
            id,
            title: cluster.title,
            kind: FeatureKind::Capability,
            parent: Some(domain_id.clone()),
            summary: cluster.summary,
            status_note: None,
            files: cluster.files.into_iter().collect(),
            relations: Vec::new(),
            provenance: FeatureProvenance::default(),
        });
    }
    capabilities.sort_by(|a, b| a.id.cmp(&b.id));
    features.extend(capabilities);

    let mut registry = FeatureRegistry {
        schema_version: SCHEMA_VERSION,
        initiative_id,
        boundary,
        features,
        intent: Vec::new(),
    };
    infer_acyclic_depends(&graph, &mut registry);
    let consistency = validate_registry(&registry);
    if !consistency.is_clean() {
        return Err(format!(
            "generated registry failed validation: {consistency:?}"
        ));
    }
    Ok((registry, graph))
}

fn cmd_generate(args: &[String]) -> Result<i32, String> {
    let opts = parse_generate_opts(args)?;
    let apply = opts.mode.is_apply();
    if apply && opts.registry.exists() && !opts.mode.is_force() {
        return Err(format!(
            "registry {} already exists; re-run with --force to overwrite",
            opts.registry.display()
        ));
    }
    let (registry, graph) = build_generated_registry(&opts.root, &opts.registry, apply)?;
    let truth = feature_deps::truth(&graph, &registry, &TruthPolicy::default(), &utc_today());
    let purity = feature_deps::check_purity(&registry, Some(&graph));
    let total_files: usize = registry.features.iter().map(|f| f.files.len()).sum();

    if apply {
        save_registry_atomic(&opts.registry, &registry)?;
    }

    if opts.json || !apply {
        let payload = json!({
            "schema_version": 1,
            "applied": apply,
            "dry_run": !apply,
            "root": opts.root.display().to_string(),
            "registry_path": opts.registry.display().to_string(),
            "feature_count": registry.features.len(),
            "covered_files": total_files,
            "truth_counts": truth.counts,
            "purity": purity,
            "registry": registry,
        });
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("serialize generate output: {error}"))?;
        println!("{text}");
    } else {
        println!(
            "generated {} feature(s) covering {} file(s) at {} (purity errors: {}, truth errors: {})",
            registry.features.len(),
            total_files,
            opts.registry.display(),
            purity.counts.error,
            truth.counts.error,
        );
    }
    Ok(0)
}

struct SyncOpts {
    root: PathBuf,
    registry: PathBuf,
    policy: Option<PathBuf>,
    apply: bool,
    json: bool,
}

fn parse_sync_opts(args: &[String]) -> Result<SyncOpts, String> {
    const SYNC_FLAGS: [&str; 3] = ["root", "registry", "policy"];
    let flags = crate::Flags::parse_with_switches(args, &["apply", "json"])?;
    if let Some(unknown) = flags.names().find(|name| !SYNC_FLAGS.contains(name)) {
        return Err(format!("unexpected flag --{unknown}"));
    }
    let root = flags.get("root").map_or_else(default_root, PathBuf::from);
    let registry = flags
        .get("registry")
        .map_or_else(|| default_registry_path(&root), PathBuf::from);
    let policy = flags.get("policy").map(PathBuf::from);
    Ok(SyncOpts {
        root,
        registry,
        policy,
        apply: flags.switch("apply"),
        json: flags.switch("json"),
    })
}

fn strip_stale_references(
    registry: &mut FeatureRegistry,
    in_scope: &BTreeSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    let mut stale_files = Vec::new();
    let mut stale_provenance = Vec::new();
    for node in &mut registry.features {
        let mut kept_files = Vec::with_capacity(node.files.len());
        for raw in &node.files {
            if normalize_repo_path(raw)
                .ok()
                .is_some_and(|norm| in_scope.contains(&norm))
            {
                kept_files.push(raw.clone());
            } else {
                stale_files.push(json!({ "feature_id": node.id, "path": raw }));
            }
        }
        node.files = kept_files;

        for (field, list) in [
            ("tests", &mut node.provenance.tests),
            ("artifacts", &mut node.provenance.artifacts),
        ] {
            let mut kept = Vec::with_capacity(list.len());
            for raw in list.iter() {
                let keep = !looks_like_repo_path(raw)
                    || normalize_repo_path(raw)
                        .ok()
                        .is_some_and(|norm| in_scope.contains(&norm));
                if keep {
                    kept.push(raw.clone());
                } else {
                    stale_provenance.push(json!({
                        "feature_id": node.id,
                        "field": field,
                        "path": raw,
                    }));
                }
            }
            *list = kept;
        }
    }
    (stale_files, stale_provenance)
}

fn path_tokens(path: &str) -> BTreeSet<String> {
    path.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| tok.len() >= 2)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn dir_cohesion_key(wild: &str, feature: &FeatureNode) -> (bool, usize, usize, usize, usize, bool) {
    let wild_dir = dir_of(wild);
    let wild_segs: Vec<&str> = wild_dir.split('/').filter(|s| !s.is_empty()).collect();
    let mut same_dir_hits = 0usize;
    let mut max_prefix_segs = 0usize;
    let mut max_prefix_hits = 0usize;

    for existing in &feature.files {
        let ex_dir = dir_of(existing);
        if ex_dir == wild_dir {
            same_dir_hits += 1;
        }
        let shared = ex_dir
            .split('/')
            .filter(|s| !s.is_empty())
            .zip(wild_segs.iter().copied())
            .take_while(|(a, b)| a == b)
            .count();
        if shared > max_prefix_segs {
            max_prefix_segs = shared;
            max_prefix_hits = 1;
        } else if shared == max_prefix_segs && shared > 0 {
            max_prefix_hits += 1;
        }
    }

    let wild_toks = path_tokens(wild);
    let mut feature_toks = path_tokens(&feature.id);
    feature_toks.extend(path_tokens(&feature.title));
    let stem_hits = wild_toks.intersection(&feature_toks).count();
    let non_root = !feature.kind.may_be_root();

    (
        same_dir_hits > 0,
        max_prefix_segs,
        stem_hits,
        same_dir_hits,
        max_prefix_hits,
        non_root,
    )
}

fn best_affinity_for_wild(
    wild: &str,
    eligible_indices: &[usize],
    features: &[FeatureNode],
    file_to_features: &BTreeMap<String, BTreeSet<usize>>,
    graph: &CodeGraph,
) -> Option<(usize, usize, Vec<String>)> {
    let mut scores: BTreeMap<usize, (usize, Vec<String>)> = BTreeMap::new();
    for edge in &graph.edges {
        let neighbor = if edge.from == wild {
            &edge.to
        } else if edge.to == wild {
            &edge.from
        } else {
            continue;
        };
        let Some(owners) = file_to_features.get(neighbor) else {
            continue;
        };
        let owner_count = owners.len().max(1);
        let base = if edge.scope == Scope::Prod && !edge.kind.is_structural() {
            30usize
        } else if edge.kind.is_structural() {
            20
        } else {
            10
        };
        let weight = ((base * 10) / owner_count).max(1);
        let desc = format!("{}:{} -> {}", edge.from, edge.line, edge.to);
        for &owner_idx in owners {
            let entry = scores.entry(owner_idx).or_insert_with(|| (0, Vec::new()));
            entry.0 += weight;
            if entry.1.len() < feature_deps::EVIDENCE_LIMIT {
                entry.1.push(desc.clone());
            }
        }
    }

    eligible_indices
        .iter()
        .filter_map(|&idx| scores.remove(&idx).map(|(score, ev)| (idx, score, ev)))
        .max_by(|(i1, s1, _), (i2, s2, _)| {
            s1.cmp(s2)
                .then_with(|| {
                    dir_cohesion_key(wild, &features[*i1])
                        .cmp(&dir_cohesion_key(wild, &features[*i2]))
                })
                .then_with(|| features[*i2].id.cmp(&features[*i1].id))
        })
}

fn assign_pass_code_affinity(
    registry: &mut FeatureRegistry,
    eligible: &[usize],
    remaining: &mut Vec<String>,
    file_to_features: &mut BTreeMap<String, BTreeSet<usize>>,
    touched_features: &mut BTreeSet<usize>,
    graph: &CodeGraph,
) -> Vec<Value> {
    let mut assigned = Vec::new();
    loop {
        let mut best_global: Option<(usize, usize, usize, Vec<String>)> = None;
        for (pos, wild) in remaining.iter().enumerate() {
            if let Some((feat_idx, score, ev)) =
                best_affinity_for_wild(wild, eligible, &registry.features, file_to_features, graph)
            {
                let candidate_key = (score, dir_cohesion_key(wild, &registry.features[feat_idx]));
                let replace = match &best_global {
                    None => true,
                    Some((prev_pos, prev_feat, prev_score, _)) => {
                        let prev_key = (
                            *prev_score,
                            dir_cohesion_key(&remaining[*prev_pos], &registry.features[*prev_feat]),
                        );
                        candidate_key > prev_key
                            || (candidate_key == prev_key && wild < &remaining[*prev_pos])
                    }
                };
                if replace {
                    best_global = Some((pos, feat_idx, score, ev));
                }
            }
        }
        let Some((pos, feat_idx, score, evidence)) = best_global else {
            break;
        };
        let path = remaining.remove(pos);
        registry.features[feat_idx].files.push(path.clone());
        file_to_features
            .entry(path.clone())
            .or_default()
            .insert(feat_idx);
        touched_features.insert(feat_idx);
        assigned.push(json!({
            "path": path,
            "feature_id": registry.features[feat_idx].id,
            "strategy": "code_graph_affinity",
            "score": score,
            "evidence": evidence,
        }));
    }
    assigned
}

fn assign_wild_files_sync(
    registry: &mut FeatureRegistry,
    wild_paths: &[String],
    graph: &CodeGraph,
) -> Result<Vec<Value>, String> {
    if wild_paths.is_empty() {
        return Ok(Vec::new());
    }
    let eligible: Vec<usize> = registry
        .features
        .iter()
        .enumerate()
        .filter_map(|(idx, f)| (f.kind != FeatureKind::Domain).then_some(idx))
        .collect();
    if eligible.is_empty() {
        return Err("registry has no non-domain feature node to receive wild files".to_string());
    }

    let mut file_to_features: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for &idx in &eligible {
        for path in &registry.features[idx].files {
            if let Ok(norm) = normalize_repo_path(path) {
                file_to_features.entry(norm).or_default().insert(idx);
            }
        }
    }

    let mut remaining: Vec<String> = wild_paths.to_vec();
    let mut touched_features: BTreeSet<usize> = BTreeSet::new();
    let mut assigned = assign_pass_code_affinity(
        registry,
        &eligible,
        &mut remaining,
        &mut file_to_features,
        &mut touched_features,
        graph,
    );

    // Pass 2: directory cohesion fallback for remaining files.
    for path in remaining {
        let feat_idx = *eligible
            .iter()
            .max_by(|&&i1, &&i2| {
                dir_cohesion_key(&path, &registry.features[i1])
                    .cmp(&dir_cohesion_key(&path, &registry.features[i2]))
                    .then_with(|| registry.features[i2].id.cmp(&registry.features[i1].id))
            })
            .expect("eligible non-empty");
        let cohesion = dir_cohesion_key(&path, &registry.features[feat_idx]);
        let strategy = if cohesion.1 > 0 || cohesion.2 > 0 {
            "directory_cohesion"
        } else {
            "fallback_cohesion"
        };
        registry.features[feat_idx].files.push(path.clone());
        touched_features.insert(feat_idx);
        assigned.push(json!({
            "path": path,
            "feature_id": registry.features[feat_idx].id,
            "strategy": strategy,
            "shared_dir_segments": cohesion.1,
            "token_hits": cohesion.2,
        }));
    }

    for idx in touched_features {
        registry.features[idx].files.sort();
        registry.features[idx].files.dedup();
    }
    Ok(assigned)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct FindingKey<'a> {
    code: &'static str,
    waived: bool,
    from: &'a [String],
    to: &'a [String],
    features: &'a [String],
}

fn finding_key(f: &Finding) -> FindingKey<'_> {
    FindingKey {
        code: f.code.as_str(),
        waived: f.waived,
        from: &f.from_any_of,
        to: &f.to_any_of,
        features: &f.features,
    }
}

fn compute_truth_deltas(before: &TruthReport, after: &TruthReport) -> Value {
    let before_keys: BTreeSet<FindingKey<'_>> = before.findings.iter().map(finding_key).collect();
    let after_keys: BTreeSet<FindingKey<'_>> = after.findings.iter().map(finding_key).collect();
    let added: Vec<&Finding> = after
        .findings
        .iter()
        .filter(|f| !before_keys.contains(&finding_key(f)))
        .collect();
    let resolved: Vec<&Finding> = before
        .findings
        .iter()
        .filter(|f| !after_keys.contains(&finding_key(f)))
        .collect();
    json!({
        "before_counts": before.counts,
        "after_counts": after.counts,
        "added_count": added.len(),
        "resolved_count": resolved.len(),
        "added_findings": added,
        "resolved_findings": resolved,
    })
}

fn cmd_sync(args: &[String]) -> Result<i32, String> {
    let opts = parse_sync_opts(args)?;
    let registry = load_registry(&opts.registry)?;
    let policy = load_optional_truth_policy(opts.policy.as_deref())?;
    let inventory = collect_inventory(&opts.root, &registry.boundary)?;
    let (graph, _) = build_code_graph_from_inventory(&opts.root, &registry.boundary, &inventory)?;
    let today = utc_today();

    let before_scan = scan_coverage(&registry, &inventory, now_ms());
    let before_truth = feature_deps::truth(&graph, &registry, &policy, &today);
    let in_scope: BTreeSet<String> = inventory
        .iter()
        .filter(|e| {
            !e.path.ends_with('/') && match_exclusion(&registry.boundary, &e.path).is_none()
        })
        .filter_map(|e| normalize_repo_path(&e.path).ok())
        .collect();

    let mut updated = registry.clone();
    let (stale_removed, stale_provenance_removed) = strip_stale_references(&mut updated, &in_scope);
    let wild_paths: Vec<String> = before_scan
        .unassociated_files
        .iter()
        .map(|w| w.path.clone())
        .collect();
    let wild_assigned = assign_wild_files_sync(&mut updated, &wild_paths, &graph)?;

    let consistency = validate_registry(&updated);
    if !consistency.is_clean() {
        return Err(format!(
            "synced registry failed validation: {consistency:?}"
        ));
    }
    let after_scan = scan_coverage(&updated, &inventory, now_ms());
    let after_truth = feature_deps::truth(&graph, &updated, &policy, &today);
    let purity = feature_deps::check_purity(&updated, Some(&graph));
    let truth_deltas = compute_truth_deltas(&before_truth, &after_truth);
    let changed = updated != registry;

    if opts.apply && changed {
        save_registry_atomic(&opts.registry, &updated)?;
    }

    if opts.json {
        let payload = json!({
            "schema_version": 1,
            "applied": opts.apply && changed,
            "dry_run": !opts.apply,
            "changed": changed,
            "root": opts.root.display().to_string(),
            "registry_path": opts.registry.display().to_string(),
            "counts_before": before_scan.counts,
            "counts_after": after_scan.counts,
            "stale_removed": stale_removed,
            "stale_provenance_removed": stale_provenance_removed,
            "wild_assigned": wild_assigned,
            "truth_deltas": truth_deltas,
            "purity": purity,
        });
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("serialize sync report: {error}"))?;
        println!("{text}");
    } else {
        println!(
            "features sync ({}) — changed={} stale_removed={} wild_assigned={} after_wild={} after_stale={} truth_added={} truth_resolved={} purity_errors={}",
            if opts.apply { "apply" } else { "dry-run" },
            changed,
            stale_removed.len() + stale_provenance_removed.len(),
            wild_assigned.len(),
            after_scan.counts.unassociated_wild,
            after_scan.counts.stale_references,
            truth_deltas["added_count"].as_u64().unwrap_or(0),
            truth_deltas["resolved_count"].as_u64().unwrap_or(0),
            purity.counts.error,
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spawn_core::feature_coverage::{FeatureKind, FeatureNode, FeatureProvenance};

    struct Project(PathBuf);

    impl Project {
        fn new(name: &str, table: &[(&str, &str)]) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir()
                .join(format!("spawn-fi-{name}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).expect("mkdir");
            for (path, text) in table {
                let f = dir.join(path);
                fs::create_dir_all(f.parent().expect("parent")).expect("mkdir");
                fs::write(f, text).expect("write");
            }
            Self(dir)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn node(id: &str, kind: FeatureKind, parent: Option<&str>, files: &[&str]) -> FeatureNode {
        FeatureNode {
            id: id.into(),
            title: id.into(),
            kind,
            parent: parent.map(str::to_string),
            summary: id.into(),
            status_note: None,
            files: files.iter().map(|s| (*s).into()).collect(),
            relations: Vec::new(),
            provenance: FeatureProvenance::default(),
        }
    }

    fn minimal_registry(files: &[&str]) -> FeatureRegistry {
        FeatureRegistry {
            schema_version: SCHEMA_VERSION,
            initiative_id: "t559u".into(),
            boundary: BoundaryPolicy::default_spawn_boundary(),
            features: vec![
                node("domain-core", FeatureKind::Domain, None, files),
                node("cap-api", FeatureKind::Capability, Some("domain-core"), &[]),
            ],
            intent: Vec::new(),
        }
    }

    const GRAPH_PROJECT: &[(&str, &str)] = &[
        ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\"]\n"),
        (
            "core/Cargo.toml",
            "[package]\nname = \"fx-core\"\nversion = \"0.1.0\"\n",
        ),
        ("core/src/lib.rs", "pub mod util;\npub use util::clamp;\n"),
        ("core/src/util.rs", "pub fn clamp(x: i32) -> i32 { x }\n"),
        (
            "app/Cargo.toml",
            "[package]\nname = \"fx-app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfx-core = { path = \"../core\" }\n",
        ),
        (
            "app/src/main.rs",
            "use fx_core::clamp;\nfn main() { println!(\"{}\", fx_core::util::clamp(clamp(1))); }\n",
        ),
        ("README.md", "# fx\n"),
    ];

    fn graph_reg() -> FeatureRegistry {
        FeatureRegistry {
            schema_version: SCHEMA_VERSION,
            initiative_id: "fx".into(),
            boundary: BoundaryPolicy::default_generic_boundary("fx"),
            features: vec![
                node("dom-fx", FeatureKind::Domain, None, &[]),
                node(
                    "cap-app",
                    FeatureKind::Capability,
                    Some("dom-fx"),
                    &["app/Cargo.toml", "app/src/main.rs"],
                ),
                node(
                    "cap-core",
                    FeatureKind::Capability,
                    Some("dom-fx"),
                    &["core/Cargo.toml", "core/src/lib.rs", "core/src/util.rs"],
                ),
            ],
            intent: Vec::new(),
        }
    }

    fn gargs(p: &Project, extra: &[&str]) -> Vec<String> {
        let mut a = vec![
            "--root".into(),
            p.0.display().to_string(),
            "--registry".into(),
            p.0.join("registry.json").display().to_string(),
        ];
        a.extend(extra.iter().map(|s| (*s).into()));
        a
    }

    #[test]
    fn scan_exclusions_symlinks_permissions_associate_and_project_root_matrix() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let p = Project::new(
            "scan",
            &[
                ("src/lib.rs", "pub fn ok() {}\n"),
                ("src/wild.rs", "pub fn wild() {}\n"),
                ("target/debug/bin", "bin"),
                ("secrets/api.key", "secret"),
                (".env", "TOKEN=nope"),
                (".git", "gitdir: /tmp/fake\n"),
                ("src/lib.rs.bk", "bk"),
                ("rsi/.gate-owner/lease", "pid=1"),
            ],
        );
        let outside = Project::new("outside", &[("outside.txt", "no")]);
        symlink(&outside.0, p.0.join("escape_dir")).unwrap();
        symlink(outside.0.join("outside.txt"), p.0.join("escape_file.txt")).unwrap();
        symlink(p.0.join("src/lib.rs"), p.0.join("in_root_link.rs")).unwrap();
        fs::set_permissions(p.0.join("secrets"), fs::Permissions::from_mode(0o000)).unwrap();

        let reg_path = p.0.join("docs/feature-map/registry.json");
        save_registry_atomic(
            &reg_path,
            &minimal_registry(&[
                "src/lib.rs",
                "src/deleted.rs",
                "docs/feature-map/registry.json",
                "in_root_link.rs",
            ]),
        )
        .unwrap();
        let report = scan_project_root(&p.0, &load_registry(&reg_path).unwrap()).unwrap();
        let _ = fs::set_permissions(p.0.join("secrets"), fs::Permissions::from_mode(0o700));
        assert_eq!(
            (
                report.counts.unassociated_wild,
                report.counts.stale_references
            ),
            (1, 1)
        );
        assert_eq!(report.unassociated_files[0].path, "src/wild.rs");
        assert!(
            report
                .excluded_files
                .iter()
                .any(|e| e.path == "secrets/" && e.category == "secrets")
        );
        assert!(
            report
                .excluded_files
                .iter()
                .any(|e| e.path == ".git" && e.rule_id == "vcs-metadata")
        );

        let (upd, after) = associate_and_save(
            &p.0,
            &reg_path,
            "src/wild.rs",
            &["domain-core".into(), "cap-api".into()],
        )
        .unwrap();
        assert_eq!(
            (
                upd.all_associated_features.len(),
                after.counts.unassociated_wild,
                after.counts.multi_feature_files
            ),
            (2, 0, 1)
        );
        assert!(
            associate_and_save(&p.0, &reg_path, ".env", &["domain-core".into()])
                .unwrap_err()
                .contains("excluded")
        );

        // Writable & read-only payload probes.
        assert_eq!(
            api_coverage_payload(&p.0, &reg_path).unwrap()["registry_writable"],
            json!(true)
        );
        fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o444)).unwrap();
        let ro = probe_registry_writable(&reg_path);
        fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o644)).unwrap();
        if !ro.writable {
            assert!(ro.read_only_reason.unwrap().contains("registry.json"));
        }

        // project_root_for_registry: conventional, dot-dot normalization, symlink-before-dot-dot.
        assert_eq!(
            project_root_for_registry(Path::new("/srv/acme/docs/feature-map/registry.json")),
            PathBuf::from("/srv/acme")
        );
        assert_eq!(
            normalize_lexically(Path::new("/srv/spawn/rsi/backlog/../../../acme/./x.json")),
            PathBuf::from("/srv/acme/x.json")
        );
        let base = Project::new("root-sym", &[("real/acme/meta/features.json", "{}")]);
        fs::create_dir_all(base.0.join("real/acme/.git")).unwrap();
        fs::create_dir_all(base.0.join("real/acme/meta/run")).unwrap();
        fs::create_dir_all(base.0.join("spawn/.git")).unwrap();
        symlink(base.0.join("real/acme/meta/run"), base.0.join("spawn/run")).unwrap();
        assert_eq!(
            project_root_for_registry(&base.0.join("spawn/run/../features.json")),
            fs::canonicalize(base.0.join("real/acme")).unwrap()
        );
    }

    #[test]
    fn graph_deps_purity_go_and_cli_check_contracts() {
        use std::os::unix::fs::symlink;

        let p = Project::new("graph", GRAPH_PROJECT);
        let reg_path = p.0.join("registry.json");
        let mut reg = graph_reg();
        reg.features[1].files.extend([
            "Cargo.toml".into(),
            "README.md".into(),
            "registry.json".into(),
        ]);
        save_registry_atomic(&reg_path, &reg).unwrap();

        let (payload, _) = graph_payload(
            &parse_graph_opts(&gargs(&p, &["--from", "cap-app", "--to", "cap-core"])).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["feature_edges"][0]["status"], json!("undeclared"));
        assert_eq!(
            payload["truth"]["findings"][0]["code"],
            json!("under_declared")
        );
        let (unit_p, _) =
            graph_payload(&parse_graph_opts(&gargs(&p, &["--level", "unit", "--json"])).unwrap())
                .unwrap();
        assert_eq!(unit_p["unit_edges"][0]["declared"], json!(true));
        assert!(parse_graph_opts(&gargs(&p, &["--level", "crate"])).is_err());
        assert!(
            graph_payload(&parse_graph_opts(&gargs(&p, &["--feature", "nope"])).unwrap()).is_err()
        );

        // Byte-identical & clock-free + symlink/oversize skipped.
        let s1 = serde_json::to_string_pretty(
            &graph_payload(&parse_graph_opts(&gargs(&p, &["--json"])).unwrap())
                .unwrap()
                .0,
        )
        .unwrap();
        let s2 = serde_json::to_string_pretty(
            &graph_payload(&parse_graph_opts(&gargs(&p, &["--json"])).unwrap())
                .unwrap()
                .0,
        )
        .unwrap();
        assert!(s1 == s2 && !s1.contains("_ms"));
        fs::create_dir_all(p.0.join("core/secrets")).unwrap();
        fs::write(
            p.0.join("core/secrets/k.rs"),
            "pub fn leaked_secret_fn() {}\n",
        )
        .unwrap();
        symlink("../secrets/k.rs", p.0.join("core/src/link.rs")).unwrap();
        let (fp, _) =
            graph_payload(&parse_graph_opts(&gargs(&p, &["--level", "file"])).unwrap()).unwrap();
        assert!(!fp.to_string().contains("leaked_secret"));
        let _ = fs::remove_file(p.0.join("core/src/link.rs"));
        let _ = fs::remove_dir_all(p.0.join("core/secrets"));

        // CLI check: deps report/enforce, purity enforce, bogus mode, usage sync.
        let run = |extra: &[&str]| {
            command(
                &std::iter::once("check".into())
                    .chain(gargs(&p, extra))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(run(&["--deps", "report"]), Ok(0));
        assert_eq!(run(&["--deps", "enforce"]), Ok(1));
        assert_eq!(run(&["--purity", "enforce"]), Ok(0));
        assert!(run(&["--deps", "bogus"]).is_err());
        assert!(
            USAGE
                .lines()
                .any(|l| l.trim_start() == GRAPH_USAGE.strip_prefix("usage: ").unwrap())
        );

        // Go module support.
        let gp = Project::new(
            "go",
            &[
                ("go.mod", "module github.com/acme/node\n\ngo 1.26\n"),
                (
                    "cmd/node/main.go",
                    "package main\nimport \"github.com/acme/node/front\"\nfunc main() {}\n",
                ),
                ("front/edge.go", "package front\n"),
            ],
        );
        let (gen_reg, gen_g) =
            build_generated_registry(&gp.0, &gp.0.join("docs/feature-map/registry.json"), false)
                .unwrap();
        assert_eq!(gen_g.units[0].id, "go:github.com/acme/node");
        assert!(feature_deps::check_purity(&gen_reg, Some(&gen_g)).is_clean());
    }

    #[test]
    fn snapshot_binding_and_tamper_fail_closed_matrix() {
        use crate::config::FeatureCoverageSource;
        use crate::feature_landings::sha256_hex;

        let p = Project::new(
            "snap",
            &[
                ("src/lib.rs", "pub fn ok() {}\n"),
                ("src/wild.rs", "pub fn w() {}\n"),
            ],
        );
        let reg_path = p.0.join(DEFAULT_REGISTRY_REL);
        save_registry_atomic(&reg_path, &minimal_registry(&["src/lib.rs"])).unwrap();
        let expected_sha = sha256_hex(&fs::read(&reg_path).unwrap());
        let git = |args: &[&str]| {
            let out = spawn_host::test_git_command()
                .args([
                    "-c",
                    "user.name=cklxx",
                    "-c",
                    "user.email=cklxx@users.noreply.github.com",
                    "-C",
                ])
                .arg(&p.0)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "snap"]);
        let head = git(&["rev-parse", "HEAD"]);

        let snap_dir = Project::new("snap-out", &[]);
        let snap_path = snap_dir.0.join("feature-coverage.json");
        assert_eq!(
            cmd_scan(&[
                "--root".into(),
                p.0.display().to_string(),
                "--registry".into(),
                reg_path.display().to_string(),
                "--snapshot".into(),
                "--out".into(),
                snap_path.display().to_string()
            ]),
            Ok(0)
        );
        let live = api_coverage_payload(&p.0, &reg_path).unwrap();
        fs::remove_dir_all(&p.0).unwrap();
        let loaded = load_coverage_snapshot(&snap_path).unwrap();
        assert_eq!(
            (
                loaded.registry_writable,
                loaded.registry_sha256.as_deref(),
                loaded.snapshot_head.as_deref()
            ),
            (false, Some(expected_sha.as_str()), Some(head.as_str()))
        );
        let served =
            api_coverage_payload_from_source(&FeatureCoverageSource::PrecomputedSnapshot {
                snapshot_path: snap_path.clone(),
            })
            .unwrap();
        assert_eq!(served["report"]["counts"], live["report"]["counts"]);
        let mut tampered = serde_json::to_value(&loaded).unwrap();
        tampered["registry_writable"] = json!(true);
        fs::write(&snap_path, tampered.to_string()).unwrap();
        assert!(
            !load_coverage_snapshot(&snap_path)
                .unwrap()
                .registry_writable
        );
        for (field, bad) in [
            ("snapshot_head", "not-a-commit"),
            ("registry_sha256", "ABC"),
        ] {
            let mut v = serde_json::to_value(&loaded).unwrap();
            v[field] = json!(bad);
            let bp = snap_dir.0.join(format!("{field}.json"));
            fs::write(&bp, v.to_string()).unwrap();
            assert!(load_coverage_snapshot(&bp).is_err());
        }
        assert!(load_coverage_snapshot(&snap_dir.0.join("missing.json")).is_err());
    }

    #[test]
    fn planned_backlog_and_root_intent_fail_closed_matrix() {
        let b = Project::new(
            "bl-intent",
            &[("crates/demo/src/lib.rs", "pub fn api() {}\n")],
        );
        let breg = b.0.join(DEFAULT_REGISTRY_REL);
        let obj = "docs/feature-map/backlog/core/001.json";
        fs::create_dir_all(b.0.join("docs/feature-map/backlog/core")).unwrap();
        let cargs = [
            "--root".into(),
            b.0.display().to_string(),
            "--registry".into(),
            breg.display().to_string(),
        ];
        let reg_v: FeatureRegistry = serde_json::from_value(json!({
            "schema_version": SCHEMA_VERSION, "initiative_id": "t",
            "boundary": BoundaryPolicy::default_spawn_boundary(),
            "intent": [{"id": "i1", "statement": "serve"}],
            "features": [
                {"id": "domain-core", "title": "Core", "kind": "domain", "summary": "c", "files": [DEFAULT_REGISTRY_REL, obj]},
                {"id": "cap-api", "title": "API", "kind": "capability", "summary": "a", "parent": "domain-core",
                 "files": ["crates/demo/src/lib.rs"], "derives_from": ["i1"],
                 "verification": {"check": {"kind": "check", "name": "clippy"}}}
            ]
        }))
        .unwrap();
        save_registry_atomic(&breg, &reg_v).unwrap();
        fs::write(
            b.0.join(obj),
            r#"{"id":1,"title":"A","prompt":"p","feature":"cap-api"}"#,
        )
        .unwrap();
        assert_eq!(cmd_check(&cargs), Ok(0));
        fs::write(b.0.join(obj), "{ bad").unwrap();
        assert_eq!(cmd_check(&cargs), Ok(1));
        fs::write(
            b.0.join(obj),
            r#"{"id":1,"title":"A","prompt":"p","feature":"cap-api"}"#,
        )
        .unwrap();
        let mut orphan_val = serde_json::to_value(&reg_v).unwrap();
        orphan_val["features"][1]["derives_from"] = serde_json::json!([]);
        let orphan: FeatureRegistry = serde_json::from_value(orphan_val).unwrap();
        save_registry_atomic(&breg, &orphan).unwrap();
        assert_eq!(cmd_check(&cargs), Ok(1));
    }
}
