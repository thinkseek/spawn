//! IO adapter, CLI subcommand (`spawn features`), HTTP payload builders for
//! feature-map coverage/unassociated-file scanning, and read-only code graph.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::feature_coverage::{
    AssociationUpdate, BoundaryPolicy, CompiledBoundary, FeatureKind, FeatureNode,
    FeatureProvenance, FeatureRegistry, FeatureRelation, InventoryEntry, RelationKind,
    SCHEMA_VERSION, ScanReport, associate_file, looks_like_repo_path, match_exclusion,
    normalize_repo_path, scan_coverage, validate_registry,
};
use spawn_core::feature_deps::{
    self, CodeGraph, Diagnostic, DiagnosticCode, FeatureEdge, FeatureIndex, FileEdge, Finding,
    PurityReport, Scope, TruthCounts, TruthPolicy,
};
use spawn_core::server_error::now_ms;

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for c in path.components() {
        match c {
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

macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !($cond) {
            return Err(format!($($arg)+));
        }
    };
}

/// Default registry path relative to the project root.
pub const DEFAULT_REGISTRY_REL: &str = "docs/feature-map/registry.json";
pub(crate) const PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON: &str = "precomputed feature coverage \
    snapshot is read-only (control plane without local source checkout)";
const MAX_COVERAGE_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;
const CATCHALL_WORDS: &str = "misc miscellaneous other others catchall unclassified uncategorized unsorted leftover leftovers everything grabbag";
const COMPANION_DIRS: &str =
    "docs doc tests test rsi deploy scripts evals examples benches fixtures .github";
const GRAPH_USAGE: &str = "usage: spawn features graph [--root <dir>] [--registry <file>] [--level file|unit|feature] [--from <id|path>] [--to <id|path>] [--feature <id>] [--json]";
const PLAN_WAVES_USAGE: &str =
    "usage: spawn features plan-waves [--root <dir>] [--registry <file>] [--json]";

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

pub fn default_root() -> PathBuf {
    crate::config::feature_root_override()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub fn default_registry_path(root: &Path) -> PathBuf {
    crate::config::feature_registry_override().unwrap_or_else(|| root.join(DEFAULT_REGISTRY_REL))
}

fn real_registry_path(registry: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(registry) {
        return real;
    }
    if let (Some(parent), Some(name)) = (registry.parent(), registry.file_name()) {
        let p = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(real) = fs::canonicalize(p) {
            return real.join(name);
        }
    }
    normalize_lexically(registry)
}

pub fn project_root_for_registry(registry: &Path) -> PathBuf {
    let real = real_registry_path(registry);
    let conv: PathBuf = DEFAULT_REGISTRY_REL.split('/').collect();
    if real.ends_with(&conv)
        && let Some(root) = real.ancestors().nth(conv.components().count())
    {
        return if root.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            root.to_path_buf()
        };
    }
    let parent = real
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(parent)
        .to_path_buf()
}

pub fn load_registry(path: &Path) -> Result<FeatureRegistry, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("read feature registry {}: {e}", path.display()))?;
    let reg: FeatureRegistry = serde_json::from_str(&raw)
        .map_err(|e| format!("parse feature registry {}: {e}", path.display()))?;
    if reg.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported feature registry schema_version {} in {} (expected {SCHEMA_VERSION})",
            reg.schema_version,
            path.display()
        ));
    }
    Ok(reg)
}

fn epoch_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

pub(crate) fn write_text_atomic(
    path: &Path,
    payload: &str,
    unix_mode: Option<u32>,
    kind: &str,
) -> Result<(), String> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(p).map_err(|e| format!("create {kind} dir {}: {e}", p.display()))?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output.json");
    let tmp = parent.join(format!(
        ".{fname}.tmp.{}.{}",
        std::process::id(),
        epoch_nanos()
    ));
    let res = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(mode);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("create temp {kind} {}: {e}", tmp.display()))?;
        f.write_all(payload.as_bytes())
            .map_err(|e| format!("write temp {kind} {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::PermissionsExt as _;
            f.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|e| format!("chmod temp {kind} {}: {e}", tmp.display()))?;
        }
        f.sync_all()
            .map_err(|e| format!("sync temp {kind} {}: {e}", tmp.display()))?;
        drop(f);
        fs::rename(&tmp, path).map_err(|e| {
            format!(
                "rename temp {kind} {} -> {}: {e}",
                tmp.display(),
                path.display()
            )
        })
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn save_registry_atomic(path: &Path, registry: &FeatureRegistry) -> Result<(), String> {
    let mut payload = serde_json::to_string_pretty(registry)
        .map_err(|e| format!("serialize feature registry: {e}"))?;
    payload.push('\n');
    write_text_atomic(path, &payload, None, "registry")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryWritability {
    pub writable: bool,
    pub read_only_reason: Option<String>,
}

pub fn probe_registry_writable(registry_path: &Path) -> RegistryWritability {
    let ro = |reason: String| RegistryWritability {
        writable: false,
        read_only_reason: Some(reason),
    };
    if registry_path.exists()
        && let Err(e) = OpenOptions::new().write(true).open(registry_path)
    {
        return ro(format!(
            "the feature registry {} is read-only ({}); this looks like a deployed controller tree, \
             so associations cannot be saved here: associate files in a writable checkout and deploy again",
            registry_path.display(),
            e.kind()
        ));
    }
    let mut dir = registry_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    while !dir.is_dir() {
        if let Some(p) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            dir = p.to_path_buf();
        } else {
            dir = PathBuf::from(".");
            break;
        }
    }
    let probe = dir.join(format!(
        ".registry-write-probe.{}.{}.tmp",
        std::process::id(),
        epoch_nanos()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            RegistryWritability {
                writable: true,
                read_only_reason: None,
            }
        }
        Err(e) => ro(format!(
            "the directory {} holding the feature registry is read-only ({}), and an atomic save needs to create \
             a temp file beside the registry; this looks like a deployed controller tree, so associations cannot \
             be saved here: associate files in a writable checkout and deploy again",
            dir.display(),
            e.kind()
        )),
    }
}

fn git_tracked_files(root: &Path) -> BTreeSet<String> {
    let Ok(out) = crate::sources::controller_git()
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
    else {
        return BTreeSet::new();
    };
    if !out.status.success() {
        return BTreeSet::new();
    }
    out.stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| std::str::from_utf8(s).ok())
        .map(|s| s.replace('\\', "/"))
        .collect()
}

pub fn collect_inventory(
    root: &Path,
    boundary: &BoundaryPolicy,
) -> Result<Vec<InventoryEntry>, String> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|e| format!("resolve project root {}: {e}", root.display()))?;
    if !canonical_root.is_dir() {
        return Err(format!(
            "project root {} is not a directory",
            canonical_root.display()
        ));
    }
    let tracked = git_tracked_files(&canonical_root);
    let compiled = CompiledBoundary::new(boundary);
    let mut entries = Vec::new();
    walk_dir(
        &canonical_root,
        &canonical_root,
        "",
        &compiled,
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
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("read directory {}: {e}", dir.display()))?
        .map(|item| {
            item.map(|e| e.path())
                .map_err(|e| format!("read entry in {}: {e}", dir.display()))
        })
        .collect::<Result<_, _>>()?;
    children.sort();
    let mk_file = |rel: String, is_tracked: bool, len: u64| {
        let excl = boundary.match_exclusion(&rel).is_some();
        InventoryEntry {
            path: rel,
            tracked: !excl && is_tracked,
            size_bytes: if excl { 0 } else { len },
            sha256: None,
        }
    };
    for child in children {
        let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let rel = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            match fs::canonicalize(&child) {
                Ok(res) if res.starts_with(canonical_root) && res.is_file() => {
                    let tr = tracked.contains(&rel);
                    out.push(mk_file(rel, tr, meta.len()));
                }
                Err(_) if tracked.contains(&rel) => out.push(mk_file(rel, true, meta.len())),
                _ => {}
            }
        } else if ft.is_dir() {
            if boundary.match_directory_exclusion(&rel).is_some() {
                out.push(InventoryEntry {
                    path: format!("{rel}/"),
                    tracked: false,
                    size_bytes: 0,
                    sha256: None,
                });
            } else {
                walk_dir(canonical_root, &child, &rel, boundary, tracked, out)?;
            }
        } else if ft.is_file() {
            let tr = tracked.contains(&rel);
            out.push(mk_file(rel, tr, meta.len()));
        }
    }
    Ok(())
}

pub fn scan_project_root(root: &Path, registry: &FeatureRegistry) -> Result<ScanReport, String> {
    Ok(scan_coverage(
        registry,
        &collect_inventory(root, &registry.boundary)?,
        now_ms(),
    ))
}

pub fn associate_and_save(
    root: &Path,
    registry_path: &Path,
    path: &str,
    feature_ids: &[String],
) -> Result<(AssociationUpdate, ScanReport), String> {
    let mut reg = load_registry(registry_path)?;
    let inv = collect_inventory(root, &reg.boundary)?;
    let update = associate_file(&mut reg, path, feature_ids, &inv)?;
    save_registry_atomic(registry_path, &reg)?;
    Ok((update, scan_coverage(&reg, &inv, now_ms())))
}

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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApiCoveragePayload {
    pub root: String,
    pub registry_path: String,
    pub registry_writable: bool,
    pub read_only_reason: Option<String>,
    pub report: ScanReport,
    pub features: Vec<ApiCoverageFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_sha256: Option<String>,
}

pub fn api_coverage_payload(root: &Path, registry_path: &Path) -> Result<Value, String> {
    let reg = load_registry(registry_path)?;
    let report = scan_project_root(root, &reg)?;
    serialize_api_payload(&build_api_payload_struct(
        &reg,
        &report,
        root,
        registry_path,
        probe_registry_writable(registry_path),
    ))
}

pub fn api_coverage_snapshot_payload(
    root: &Path,
    registry_path: &Path,
) -> Result<ApiCoveragePayload, String> {
    let reg = load_registry(registry_path)?;
    let report = scan_project_root(root, &reg)?;
    let mut payload = build_api_payload_struct(
        &reg,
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

pub fn snapshot_head_for_root(root: &Path) -> Result<Option<String>, String> {
    let run = |args: &[&str]| {
        crate::sources::controller_git()
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .map_err(|e| format!("git {} in {}: {e}", args.join(" "), root.display()))
    };
    let head_out = run(&["rev-parse", "HEAD"])?;
    if head_out.status.success() {
        let head = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
        if !crate::feature_landings::is_commit_id(&head) {
            return Err(format!(
                "git rev-parse HEAD in {} printed {head:?} where a commit id belongs",
                root.display()
            ));
        }
        return Ok(Some(head));
    }
    let inside = run(&["rev-parse", "--is-inside-work-tree"])?;
    if inside.status.success() && String::from_utf8_lossy(&inside.stdout).trim() == "true" {
        return Err(format!(
            "git rev-parse HEAD in {} failed inside a git worktree: {}",
            root.display(),
            String::from_utf8_lossy(&head_out.stderr).trim()
        ));
    }
    Ok(None)
}

pub(crate) fn load_coverage_snapshot_from_file(
    file: File,
    path: &Path,
) -> Result<ApiCoveragePayload, String> {
    let disp = path.display();
    let meta = file
        .metadata()
        .map_err(|e| format!("stat coverage snapshot {disp}: {e}"))?;
    ensure!(
        meta.is_file(),
        "coverage snapshot {disp} is not a regular file"
    );
    ensure!(meta.len() > 0, "coverage snapshot {disp} is empty");
    ensure!(
        meta.len() <= MAX_COVERAGE_SNAPSHOT_BYTES,
        "coverage snapshot {disp} is {} bytes; maximum allowed is {MAX_COVERAGE_SNAPSHOT_BYTES}",
        meta.len()
    );
    let mut bytes = Vec::new();
    file.take(MAX_COVERAGE_SNAPSHOT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read coverage snapshot {disp}: {e}"))?;
    ensure!(!bytes.is_empty(), "coverage snapshot {disp} is empty");
    ensure!(
        bytes.len() as u64 <= MAX_COVERAGE_SNAPSHOT_BYTES,
        "coverage snapshot {disp} exceeds {MAX_COVERAGE_SNAPSHOT_BYTES} bytes"
    );
    let raw = String::from_utf8(bytes)
        .map_err(|e| format!("coverage snapshot {disp} is not valid UTF-8: {e}"))?;
    let mut payload: ApiCoveragePayload =
        serde_json::from_str(&raw).map_err(|e| format!("parse coverage snapshot {disp}: {e}"))?;
    ensure!(
        payload.report.schema_version == SCHEMA_VERSION,
        "unsupported coverage snapshot schema_version {} in {disp} (expected {SCHEMA_VERSION})",
        payload.report.schema_version
    );
    if let Some(h) = payload.snapshot_head.as_deref() {
        ensure!(
            crate::feature_landings::is_commit_id(h),
            "coverage snapshot {disp} has invalid snapshot_head {h:?} (expected a 40- or 64-character lowercase hex commit id)"
        );
    }
    if let Some(s) = payload.registry_sha256.as_deref() {
        ensure!(
            crate::feature_landings::is_sha256_hex(s),
            "coverage snapshot {disp} has invalid registry_sha256 {s:?} (expected 64 lowercase hex characters)"
        );
    }
    let was_writable = std::mem::replace(&mut payload.registry_writable, false);
    if was_writable
        || payload
            .read_only_reason
            .as_deref()
            .is_none_or(|r| r.trim().is_empty())
    {
        payload.read_only_reason = Some(PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON.to_string());
    }
    Ok(payload)
}

pub fn load_coverage_snapshot(snapshot_path: &Path) -> Result<ApiCoveragePayload, String> {
    let file = File::open(snapshot_path)
        .map_err(|e| format!("read coverage snapshot {}: {e}", snapshot_path.display()))?;
    load_coverage_snapshot_from_file(file, snapshot_path)
}

pub(crate) fn api_coverage_payload_from_source(
    source: &crate::config::FeatureCoverageSource,
) -> Result<Value, String> {
    match source {
        crate::config::FeatureCoverageSource::LiveRepo { root, registry } => {
            api_coverage_payload(root, registry)
        }
        crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => {
            serialize_api_payload(&load_coverage_snapshot(snapshot_path)?)
        }
    }
}

pub fn api_associate_payload(
    root: &Path,
    registry_path: &Path,
    path: &str,
    feature_ids: &[String],
) -> Result<Value, String> {
    let (update, report) = associate_and_save(root, registry_path, path, feature_ids)?;
    let reg = load_registry(registry_path)?;
    let mut payload = serialize_api_payload(&build_api_payload_struct(
        &reg,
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
    serde_json::to_value(payload).map_err(|e| format!("serialize coverage payload: {e}"))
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
        .map(|n| ApiCoverageFeature {
            id: n.id.clone(),
            title: n.title.clone(),
            kind: n.kind,
            parent: n.parent.clone(),
            summary: n.summary.clone(),
            status_note: n.status_note.clone(),
            file_count: report
                .bidirectional_index
                .feature_to_files
                .get(&n.id)
                .map_or(0, Vec::len),
            relations: n.relations.clone(),
            provenance: n.provenance.clone(),
        })
        .collect();
    ApiCoveragePayload {
        root: root.display().to_string(),
        registry_path: registry_path.display().to_string(),
        registry_writable: writability.writable,
        read_only_reason: writability.read_only_reason,
        report: report.clone(),
        features,
        snapshot_head: None,
        registry_sha256: None,
    }
}

fn parse_sub_flags(
    args: &[String],
    switches: &[&str],
    allowed: &[&str],
    usage: Option<&str>,
) -> Result<(crate::Flags, PathBuf, PathBuf), String> {
    let fmt_err = |e: String| match usage {
        Some(u) => format!("{e}\n{u}"),
        None => e,
    };
    let flags = crate::Flags::parse_with_switches(args, switches).map_err(fmt_err)?;
    if let Some(u) = flags.names().find(|n| !allowed.contains(n)) {
        return Err(fmt_err(format!("unexpected flag --{u}")));
    }
    let root = flags.get("root").map_or_else(default_root, PathBuf::from);
    let registry = flags
        .get("registry")
        .map_or_else(|| default_registry_path(&root), PathBuf::from);
    Ok((flags, root, registry))
}

fn emit_json(
    label: &str,
    value: &impl Serialize,
    out: Option<&Path>,
    pretty: bool,
    kind: &str,
) -> Result<(), String> {
    let mut text = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|e| format!("serialize {label}: {e}"))?;
    text.push('\n');
    if let Some(p) = out {
        write_text_atomic(p, &text, Some(0o644), kind)
    } else {
        print!("{text}");
        Ok(())
    }
}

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
        "priority" => crate::feature_priority::cmd_priority(rest),
        "verify" => crate::feature_verify::cmd_verify(rest),
        "observe" => crate::feature_observe::cmd_observe(rest),
        "probe" => crate::feature_observe::cmd_probe(rest),
        other => Err(format!(
            "unknown features subcommand {other:?}; expected scan, check, associate, graph, plan-waves, generate, sync, landings, or truth"
        )),
    }
}

fn cmd_landings(args: &[String]) -> Result<i32, String> {
    let (flags, root, registry) = parse_sub_flags(args, &[], &["root", "registry", "out"], None)?;
    let landings = crate::feature_landings::build(&root, &registry, &load_registry(&registry)?)?;
    let out = flags.get("out").map(PathBuf::from);
    emit_json(
        "feature landings",
        &landings,
        out.as_deref(),
        false,
        "feature landings",
    )?;
    Ok(0)
}

fn cmd_truth(args: &[String]) -> Result<i32, String> {
    let (flags, root, registry) =
        parse_sub_flags(args, &["json"], &["root", "registry", "out"], None)?;
    let head = snapshot_head_for_root(&root)?.ok_or_else(|| {
        format!(
            "spawn features truth requires {} to be a git checkout with a HEAD commit",
            root.display()
        )
    })?;
    if head.len() != 40
        || !head
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(format!(
            "spawn features truth requires a 40-character lowercase hex HEAD commit, got {head:?}"
        ));
    }
    let mut payload = crate::serve::feature_map::build_truth_payload(
        &root,
        &registry,
        Some(&head),
        &utc_today(),
    )?;
    let obj = payload
        .as_object_mut()
        .ok_or_else(|| "feature truth payload is not a JSON object".to_string())?;
    obj.insert("snapshot_head".to_string(), json!(head));
    obj.insert(
        "registry_sha256".to_string(),
        json!(crate::feature_landings::sha256_file_hex(&registry)?),
    );
    let out = flags.get("out").map(PathBuf::from);
    emit_json(
        "feature truth",
        &payload,
        out.as_deref(),
        true,
        "feature truth",
    )?;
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
    fn parse(flag: &str, v: Option<&str>) -> Result<Self, String> {
        match v {
            None => Ok(Self::Off),
            Some("report") => Ok(Self::Report),
            Some("enforce") => Ok(Self::Enforce),
            Some(o) => Err(format!("--{flag} {o:?} is not report or enforce")),
        }
    }
}

fn cmd_scan(args: &[String]) -> Result<i32, String> {
    let (flags, root, registry) = parse_sub_flags(
        args,
        &["json", "snapshot"],
        &["root", "registry", "out"],
        None,
    )?;
    let (json_out, snapshot, out) = (
        flags.switch("json"),
        flags.switch("snapshot"),
        flags.get("out").map(PathBuf::from),
    );
    if out.is_some() && !snapshot && !json_out {
        return Err("--out requires --snapshot or --json".to_string());
    }
    if snapshot {
        emit_json(
            "coverage snapshot",
            &api_coverage_snapshot_payload(&root, &registry)?,
            out.as_deref(),
            true,
            "coverage output",
        )?;
    } else {
        let report = scan_project_root(&root, &load_registry(&registry)?)?;
        if json_out {
            emit_json(
                "scan report",
                &report,
                out.as_deref(),
                true,
                "coverage output",
            )?;
        } else {
            print_human_report(&report);
        }
    }
    Ok(0)
}

fn load_optional_truth_policy(path: Option<&Path>) -> Result<TruthPolicy, String> {
    let Some(p) = path else {
        return Ok(TruthPolicy::default());
    };
    let raw =
        fs::read_to_string(p).map_err(|e| format!("read truth policy {}: {e}", p.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse truth policy {}: {e}", p.display()))
}

fn print_purity_summary(purity: &PurityReport, mode: GateMode) {
    let g = |k| purity.counts.by_code.get(k).copied().unwrap_or(0);
    println!(
        "semantic purity ({}) — errors={} warnings={} domain_direct_files={} glob_catch_all={} catch_all_bucket={} unrelated_directory_span={}",
        mode.as_str(),
        purity.counts.error,
        purity.counts.warn,
        g("domain_direct_files"),
        g("glob_catch_all"),
        g("catch_all_bucket"),
        g("unrelated_directory_span"),
    );
    for f in &purity.findings {
        let samples = if f.sample_paths.is_empty() {
            String::new()
        } else {
            format!(" [{}]", f.sample_paths.join(", "))
        };
        println!(
            "  {} {:?} {}: {}{samples}",
            f.code.as_str(),
            f.severity,
            f.feature_id,
            f.detail
        );
    }
}

fn print_truth_summary(label: &str, truth: &Value, enforced: Option<usize>) {
    let bc = &truth["counts"]["by_code"];
    if let Some(n) = enforced {
        println!(
            "dependency truth ({label}) — under_declared={} implied={} test_only={} ghost={} inverted={} unverifiable={} cycles={} waived={} enforced_violations={n}",
            count(bc, "under_declared"),
            count(bc, "implied_only"),
            count(bc, "test_only_undeclared"),
            count(bc, "ghost"),
            count(bc, "inverted"),
            count(bc, "unverifiable"),
            count(bc, "static_cycle"),
            count(&truth["counts"], "waived"),
        );
    } else {
        println!(
            "dependency truth ({label}) — under_declared={} implied={} test_only={} ghost={} inverted={} unverifiable={} cycles={} roles={} waived={}",
            count(bc, "under_declared"),
            count(bc, "implied_only"),
            count(bc, "test_only_undeclared"),
            count(bc, "ghost"),
            count(bc, "inverted"),
            count(bc, "unverifiable"),
            count(bc, "static_cycle"),
            count(bc, "kernel_leak") + count(bc, "entrypoint_imported"),
            count(&truth["counts"], "waived"),
        );
    }
    print_findings(truth, &|v| serde_json::from_value(v.clone()).ok());
}

fn cmd_check(args: &[String]) -> Result<i32, String> {
    let (flags, root, registry_path) = parse_sub_flags(
        args,
        &["json"],
        &["root", "registry", "deps", "purity", "policy", "gate"],
        None,
    )?;
    let deps = GateMode::parse("deps", flags.get("deps").as_deref())?;
    let purity_mode = GateMode::parse("purity", flags.get("purity").as_deref())?;
    let policy_path = flags.get("policy").map(PathBuf::from);
    let gate = flags
        .get("gate")
        .or_else(|| crate::config::env_value("SPAWN_GATE_SCENARIOS"))
        .map(PathBuf::from);
    if let Some(g) = gate.as_deref() {
        ensure!(g.is_dir(), "gate {} is not a directory", g.display());
    }
    let json_out = flags.switch("json");
    let registry = load_registry(&registry_path)?;
    let inventory = collect_inventory(&root, &registry.boundary)?;
    let report = scan_coverage(&registry, &inventory, now_ms());
    let backlog = crate::objectives::backlog_problems(&root, &registry, gate.as_deref());
    for p in &backlog {
        eprintln!("backlog: {p}");
    }
    let intent = spawn_core::feature_coverage::intent_problems(&registry);
    for p in &intent {
        eprintln!("intent: {p}");
    }
    let mut payload =
        serde_json::to_value(&report).map_err(|e| format!("serialize scan report: {e}"))?;
    if !intent.is_empty()
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("intent_problems".to_string(), json!(intent));
    }
    if deps == GateMode::Off && purity_mode == GateMode::Off {
        if json_out {
            emit_json("scan report", &payload, None, true, "")?;
        } else {
            print_human_report(&report);
        }
        return Ok(i32::from(
            !report.is_clean() || !backlog.is_empty() || !intent.is_empty(),
        ));
    }
    let policy = load_optional_truth_policy(policy_path.as_deref())?;
    let (graph, _) = build_code_graph_from_inventory(&root, &registry.boundary, &inventory)?;
    let truth = (deps != GateMode::Off)
        .then(|| feature_deps::truth(&graph, &registry, &policy, &utc_today()));
    let enforced: Vec<&Finding> = truth
        .as_ref()
        .map_or_else(Vec::new, feature_deps::enforced_truth_violations);
    let purity =
        (purity_mode != GateMode::Off).then(|| feature_deps::check_purity(&registry, Some(&graph)));
    if json_out {
        if let Some(obj) = payload.as_object_mut() {
            if let Some(tr) = &truth {
                obj.insert("deps_mode".to_string(), json!(deps.as_str()));
                obj.insert("deps_truth".to_string(), json!(tr));
                obj.insert("deps_enforced_violations".to_string(), json!(enforced));
            }
            if let Some(pr) = &purity {
                obj.insert("purity_mode".to_string(), json!(purity_mode.as_str()));
                let mut pj = serde_json::to_value(pr)
                    .map_err(|e| format!("serialize purity report: {e}"))?;
                if let Some(po) = pj.as_object_mut() {
                    po.insert("clean".to_string(), json!(pr.is_clean()));
                }
                obj.insert("purity".to_string(), pj);
            }
            obj.insert(
                "production_tree".to_string(),
                json!(feature_deps::production_dependency_tree(&graph, &registry)),
            );
        }
        emit_json("check report", &payload, None, true, "")?;
    } else {
        print_human_report(&report);
        if let Some(tr) = &truth {
            print_truth_summary(deps.as_str(), &json!(tr), Some(enforced.len()));
        }
        if let Some(pr) = &purity {
            print_purity_summary(pr, purity_mode);
        }
    }
    let fail = !report.is_clean()
        || !backlog.is_empty()
        || !intent.is_empty()
        || (deps == GateMode::Enforce && !enforced.is_empty())
        || (purity_mode == GateMode::Enforce && purity.as_ref().is_some_and(|p| !p.is_clean()));
    Ok(i32::from(fail))
}

fn cmd_associate(args: &[String]) -> Result<i32, String> {
    let (mut root, mut registry, mut path, mut features, mut json_out) =
        (None, None, None, Vec::new(), false);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--root" => {
                root = Some(PathBuf::from(
                    it.next().ok_or("--root requires a directory path")?,
                ));
            }
            "--registry" => {
                registry = Some(PathBuf::from(
                    it.next().ok_or("--registry requires a file path")?,
                ));
            }
            "--path" => {
                path = Some(
                    it.next()
                        .ok_or("--path requires a repository-relative path")?
                        .clone(),
                );
            }
            "--feature" => {
                features.push(it.next().ok_or("--feature requires a feature id")?.clone());
            }
            "--json" => json_out = true,
            o => return Err(format!("unexpected argument {o:?}")),
        }
    }
    let path = path.ok_or("spawn features associate requires --path <file>")?;
    ensure!(
        !features.is_empty(),
        "spawn features associate requires at least one --feature <id>"
    );
    let root = root.unwrap_or_else(default_root);
    let registry_path = registry.unwrap_or_else(|| default_registry_path(&root));
    let (update, report) = associate_and_save(&root, &registry_path, &path, &features)?;
    if json_out {
        emit_json(
            "associate output",
            &json!({ "update": update, "counts": report.counts }),
            None,
            true,
            "",
        )?;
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
        for f in &report.unassociated_files {
            println!("  - {} ({})", f.path, f.reason);
        }
    }
    if !report.stale_references.is_empty() {
        println!("stale references ({}):", report.stale_references.len());
        for s in &report.stale_references {
            println!(
                "  - {} referenced by [{}]",
                s.path,
                s.referencing_features.join(", ")
            );
        }
    }
    if !report.consistency.is_clean() {
        let cs = &report.consistency;
        for (label, list) in [
            ("duplicate feature id", &cs.duplicate_feature_ids),
            ("dangling relation", &cs.dangling_relations),
            ("self link", &cs.self_links),
            ("cycle", &cs.cycle_errors),
            ("orphan feature", &cs.orphan_features),
            ("invalid path", &cs.invalid_paths),
        ] {
            for err in list {
                println!("  ! {label}: {err}");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphLevel {
    File,
    Unit,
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
    let (flags, root, registry) = parse_sub_flags(
        args,
        &["json"],
        &["root", "registry", "level", "from", "to", "feature"],
        Some(GRAPH_USAGE),
    )?;
    let level = match flags.get("level").as_deref() {
        None | Some("feature") => GraphLevel::Feature,
        Some("file") => GraphLevel::File,
        Some("unit") => GraphLevel::Unit,
        Some(o) => {
            return Err(format!(
                "--level {o:?} is not file, unit or feature\n{GRAPH_USAGE}"
            ));
        }
    };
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

fn utc_today() -> String {
    let s = crate::backup::Stamp::at(now_ms()).text();
    format!("{}-{}-{}", &s[0..4], &s[4..6], &s[6..8])
}

pub fn build_code_graph(
    root: &Path,
    boundary: &BoundaryPolicy,
) -> Result<(CodeGraph, u128), String> {
    build_code_graph_from_inventory(root, boundary, &collect_inventory(root, boundary)?)
}

fn build_code_graph_from_inventory(
    root: &Path,
    boundary: &BoundaryPolicy,
    inventory: &[InventoryEntry],
) -> Result<(CodeGraph, u128), String> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|e| format!("resolve project root {}: {e}", root.display()))?;
    let compiled = CompiledBoundary::new(boundary);
    let mut in_scope = BTreeSet::new();
    let mut wanted = Vec::new();
    for e in inventory {
        if e.path.ends_with('/') || compiled.match_exclusion(&e.path).is_some() {
            continue;
        }
        in_scope.insert(e.path.clone());
        if spawn_codegraph::wants(&e.path) {
            wanted.push(e.path.clone());
        }
    }
    let mut parent_ok: HashMap<PathBuf, bool> = HashMap::new();
    for rel in &wanted {
        if let Some(p) = canonical_root.join(rel).parent()
            && !parent_ok.contains_key(p)
        {
            parent_ok.insert(
                p.to_path_buf(),
                fs::canonicalize(p).ok().as_deref() == Some(p),
            );
        }
    }
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 8)
        .min(wanted.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<(usize, Result<String, String>)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(rel) = wanted.get(idx) else {
                            break;
                        };
                        local.push((
                            idx,
                            read_source_with_parents(&canonical_root, rel, &parent_ok),
                        ));
                    }
                    local
                })
            })
            .collect();
        hs.into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let (mut sources, mut skipped) = (BTreeMap::new(), Vec::new());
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
    verified_parents: &HashMap<PathBuf, bool>,
) -> Result<String, String> {
    use rustix::fs::{Mode, OFlags};
    let limit = spawn_codegraph::MAX_SOURCE_BYTES;
    let path = canonical_root.join(rel);
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("not read ({})", e.kind()))?;
    if meta.file_type().is_symlink() {
        return Err("a symlink: not followed".to_string());
    }
    if !path
        .parent()
        .is_some_and(|p| verified_parents.get(p).copied().unwrap_or(false))
    {
        return Err("a directory on its path is a symlink: not followed".to_string());
    }
    let fd = rustix::fs::open(
        &path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("not opened ({e}): not followed"))?;
    let file = File::from(fd);
    let opened = file
        .metadata()
        .map_err(|e| format!("not read ({})", e.kind()))?;
    if !opened.is_file() {
        return Err("not a regular file".to_string());
    }
    let over = |b: u64| format!("{b} bytes, over the {limit} byte limit");
    if opened.len() > limit {
        return Err(over(opened.len()));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(opened.len()).unwrap_or(0));
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("not read ({})", e.kind()))?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read > limit {
        return Err(over(read));
    }
    String::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())
}

fn graph_summary(graph: &CodeGraph) -> Value {
    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_scope: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_prec: BTreeMap<&str, usize> = BTreeMap::new();
    let mut langs: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for info in graph.files.values() {
        langs.entry(info.language.as_str()).or_default().0 += 1;
    }
    for e in &graph.edges {
        *by_kind.entry(e.kind.as_str()).or_default() += 1;
        *by_scope.entry(e.scope.as_str()).or_default() += 1;
        *by_prec.entry(e.precision.as_str()).or_default() += 1;
        if let Some(info) = graph.files.get(&e.from) {
            langs.entry(info.language.as_str()).or_default().1 += 1;
        }
    }
    let mut diag_counts: BTreeMap<String, usize> = BTreeMap::new();
    for d in &graph.diagnostics {
        let code = serde_json::to_value(d.code)
            .ok()
            .and_then(|c| c.as_str().map(str::to_string))
            .unwrap_or_default();
        *diag_counts.entry(code).or_default() += 1;
    }
    let structural = graph
        .edges
        .iter()
        .filter(|e| e.kind.is_structural())
        .count();
    let dg = |k| diag_counts.get(k).copied().unwrap_or(0);
    json!({
        "files_analyzed": graph.files.len(),
        "files_parsed": graph.files.values().filter(|i| i.parsed).count(),
        "edges": graph.edges.len(),
        "structural_edges": structural,
        "dependency_edges": graph.edges.len() - structural,
        "external_imports": graph.external_imports,
        "unresolved": dg("unresolved"),
        "unresolved_items": dg("unresolved_item"),
        "reexport_too_deep": dg("reexport_too_deep"),
        "macro_guesses": by_prec.get("macro").copied().unwrap_or(0),
        "by_kind": by_kind,
        "by_scope": by_scope,
        "by_precision": by_prec,
        "languages": langs.iter().map(|(l, (f, e))| (*l, json!({ "files": f, "edges": e }))).collect::<BTreeMap<_, _>>(),
        "units": graph.units,
        "diagnostic_counts": diag_counts,
        "diagnostics": graph.diagnostics,
        "limits": spawn_codegraph::LIMITS,
    })
}

fn end_matches(
    spec: Option<&str>,
    owners: &BTreeSet<String>,
    path: &str,
    index: Option<&FeatureIndex>,
) -> bool {
    let Some(spec) = spec else {
        return true;
    };
    if let Some(idx) = index
        && idx.contains(spec)
    {
        let sub = idx.subtree(spec);
        return owners.iter().any(|o| sub.contains(o));
    }
    let s = spec.trim_end_matches('/');
    path == s || path.starts_with(&format!("{s}/"))
}

fn edge_line(e: &FileEdge) -> String {
    let via = e
        .via
        .as_deref()
        .map_or_else(String::new, |v| format!(", via {v}"));
    format!(
        "{}:{} -> {} ({}, {}{via})",
        e.from,
        e.line,
        e.to,
        e.kind.as_str(),
        e.scope.as_str()
    )
}

fn unit_edges(graph: &CodeGraph) -> Vec<Value> {
    let decl: BTreeMap<&str, &Vec<String>> = graph
        .units
        .iter()
        .map(|u| (u.id.as_str(), &u.declared_units))
        .collect();
    let unit_of = |p: &str| graph.files.get(p).and_then(|i| i.unit.as_deref());
    let mut counts: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
    for e in graph.edges.iter().filter(|e| !e.kind.is_structural()) {
        if let (Some(f), Some(t)) = (unit_of(&e.from), unit_of(&e.to))
            && f != t
        {
            let c = counts.entry((f, t)).or_default();
            c.0 += 1;
            if e.scope == Scope::Prod {
                c.1 += 1;
            }
        }
    }
    counts
        .into_iter()
        .map(|((from, to), (edges, prod_edges))| {
            json!({
                "from": from, "to": to, "edges": edges, "prod_edges": prod_edges,
                "declared": decl.get(from).is_some_and(|u| u.iter().any(|x| x == to)),
            })
        })
        .collect()
}

fn generic_boundary(root: &Path) -> BoundaryPolicy {
    let name = fs::canonicalize(root)
        .ok()
        .and_then(|r| r.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "project".to_string());
    BoundaryPolicy::default_generic_boundary(&name)
}

fn graph_payload(opts: &GraphOpts) -> Result<(Value, u128), String> {
    let registry = if opts.level == GraphLevel::Feature || opts.registry.exists() {
        Some(load_registry(&opts.registry)?)
    } else {
        None
    };
    if let Some(f) = &opts.feature {
        let Some(reg) = &registry else {
            return Err(format!(
                "--feature {f} needs a registry; {} does not exist",
                opts.registry.display()
            ));
        };
        if !FeatureIndex::new(reg).contains(f) {
            return Err(format!(
                "--feature {f:?} names no feature of {}",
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
    let Some(obj) = payload.as_object_mut() else {
        return Ok((payload, build_ms));
    };
    match opts.level {
        GraphLevel::File => {
            let idx = registry.as_ref().map(FeatureIndex::new);
            let ow = |p: &str| idx.as_ref().map(|i| i.owners(p)).unwrap_or_default();
            let edges: Vec<&FileEdge> = graph
                .edges
                .iter()
                .filter(|e| {
                    end_matches(opts.from.as_deref(), &ow(&e.from), &e.from, idx.as_ref())
                        && end_matches(opts.to.as_deref(), &ow(&e.to), &e.to, idx.as_ref())
                })
                .collect();
            obj.insert("edges".to_string(), json!(edges));
        }
        GraphLevel::Unit => {
            obj.insert("unit_edges".to_string(), json!(unit_edges(&graph)));
        }
        GraphLevel::Feature => {
            let reg = registry.ok_or_else(|| "the feature level needs a registry".to_string())?;
            let index = FeatureIndex::new(&reg);
            let projected = feature_deps::project(&graph, &reg);
            let mut truth =
                feature_deps::truth(&graph, &reg, &TruthPolicy::default(), &utc_today());
            let focus = opts.feature.as_ref().map(|id| index.subtree(id));
            let touches = |ids: &[&Vec<String>]| {
                focus
                    .as_ref()
                    .is_none_or(|fc| ids.iter().any(|s| s.iter().any(|id| fc.contains(id))))
            };
            let mut edges: Vec<FeatureEdge> = Vec::new();
            for mut e in projected.edges {
                if !touches(&[&e.from_any_of, &e.to_any_of]) {
                    continue;
                }
                let (fo, to): (BTreeSet<String>, BTreeSet<String>) = (
                    e.from_any_of.iter().cloned().collect(),
                    e.to_any_of.iter().cloned().collect(),
                );
                e.evidence.retain(|fe| {
                    end_matches(opts.from.as_deref(), &fo, &fe.from, Some(&index))
                        && end_matches(opts.to.as_deref(), &to, &fe.to, Some(&index))
                });
                if !e.evidence.is_empty() {
                    edges.push(e);
                }
            }
            truth
                .findings
                .retain(|f| touches(&[&f.from_any_of, &f.to_any_of, &f.features]));
            truth.counts = TruthCounts::of(&truth.findings);
            obj.insert("projection".to_string(), json!(projected.summary));
            obj.insert(
                "feature_edges".to_string(),
                json!(edges.iter().map(|e| json!({
                "from_any_of": e.from_any_of, "to_any_of": e.to_any_of, "status": e.status,
                "prod_edges": e.prod_edges, "other_edges": e.other_edges,
                "evidence_total": e.evidence.len(), "evidence": e.evidence,
            })).collect::<Vec<_>>()),
            );
            obj.insert("truth".to_string(), json!(truth));
            obj.insert("mode".to_string(), json!("report"));
        }
    }
    Ok((payload, build_ms))
}

fn cmd_graph(args: &[String]) -> Result<i32, String> {
    let opts = parse_graph_opts(args)?;
    let (payload, build_ms) = graph_payload(&opts)?;
    if opts.json {
        emit_json("graph", &payload, None, true, "")?;
    } else {
        print_graph_human(&opts, &payload, build_ms);
    }
    Ok(0)
}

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
    let Ok(base) = CommitId::new("0000000000000000000000000000000000000000") else {
        return (None, None);
    };
    let mut deps: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for e in &tree.edges {
        deps.entry(e.from.as_str()).or_default().push(e.to.clone());
    }
    let mk = |id: String,
              parent: Option<String>,
              layer: u32,
              kind: NodeKind,
              depends_on: Vec<String>| NodeSpec {
        id,
        parent,
        layer,
        kind,
        depends_on,
        leases: Vec::new(),
        base_commit: base.clone(),
    };
    let feat_nodes: Vec<NodeSpec> = registry
        .features
        .iter()
        .map(|f| {
            mk(
                f.id.clone(),
                Some("feature-root".to_string()),
                1,
                NodeKind::LeafUnit,
                deps.remove(f.id.as_str()).unwrap_or_default(),
            )
        })
        .collect();
    let mut nodes = vec![mk(
        "feature-root".to_string(),
        None,
        0,
        NodeKind::ContractRoot,
        Vec::new(),
    )];
    if feat_nodes.len() <= MAX_DAG_FANOUT {
        nodes.extend(feat_nodes);
    } else {
        let shards = feat_nodes.len().div_ceil(MAX_DAG_FANOUT);
        if 1 + shards + feat_nodes.len() > MAX_DAG_NODES {
            return (None, None);
        }
        for (idx, chunk) in feat_nodes.chunks(MAX_DAG_FANOUT).enumerate() {
            let sid = format!("shard-{idx:03}");
            nodes.push(mk(
                sid.clone(),
                Some("feature-root".to_string()),
                1,
                NodeKind::DomainCore,
                Vec::new(),
            ));
            for mut n in chunk.iter().cloned() {
                n.parent = Some(sid.clone());
                n.layer = 2;
                nodes.push(n);
            }
        }
    }
    let plan = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_string(),
        plan_id: "feature-map-waves".to_string(),
        root_base: base,
        budget: DagBudget {
            max_depth: MAX_DAG_DEPTH,
            max_fanout: MAX_DAG_FANOUT,
            max_nodes: MAX_DAG_NODES,
            max_rework: MAX_DAG_REWORK,
        },
        nodes,
    };
    match plan_waves(&plan) {
        Ok(s) => (Some(s.wave_count), Some(s.critical_path_len)),
        Err(_) => (None, None),
    }
}

fn cmd_plan_waves(args: &[String]) -> Result<i32, String> {
    let (flags, root, registry_path) = parse_sub_flags(
        args,
        &["json"],
        &["root", "registry"],
        Some(PLAN_WAVES_USAGE),
    )?;
    let registry = load_registry(&registry_path)?;
    let (code_graph, _) = build_code_graph(&root, &registry.boundary)?;
    let tree = feature_deps::production_dependency_tree(&code_graph, &registry);
    let (dag_waves, dag_cp) = dag_metrics_for_production_tree(&registry, &tree);
    let payload = json!({
        "schema_version": 1, "project": registry.boundary.project_name,
        "root": root.display().to_string(), "registry_path": registry_path.display().to_string(),
        "feature_count": registry.features.len(), "excluded_test_edges": tree.excluded_test_edges,
        "production_edges": tree.edges, "waves": tree.waves, "cycle_nodes": tree.cycle_nodes,
        "dag_wave_count": dag_waves, "dag_critical_path_len": dag_cp,
    });
    if flags.switch("json") {
        emit_json("plan-waves", &payload, None, true, "")?;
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
        for (i, w) in tree.waves.iter().enumerate() {
            println!("  wave {i}: {}", w.join(", "));
        }
    }
    Ok(0)
}

fn count(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or(0)
}

fn id_list(v: &Value) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("|")
}

fn print_graph_human(opts: &GraphOpts, payload: &Value, build_ms: u128) {
    let g = &payload["graph"];
    println!(
        "code graph ({}) — files={} parsed={} edges={} dependency={} structural={} units={} external_imports={} unresolved={} unresolved_items={} macro_guesses={} diagnostics={} build_ms={build_ms}",
        opts.level.as_str(),
        count(g, "files_analyzed"),
        count(g, "files_parsed"),
        count(g, "edges"),
        count(g, "dependency_edges"),
        count(g, "structural_edges"),
        g["units"].as_array().map_or(0, Vec::len),
        count(g, "external_imports"),
        count(g, "unresolved"),
        count(g, "unresolved_items"),
        count(g, "macro_guesses"),
        g["diagnostics"].as_array().map_or(0, Vec::len),
    );
    let focused = opts.from.is_some() || opts.to.is_some() || opts.feature.is_some();
    let parse_edge = |v: &Value| serde_json::from_value::<FileEdge>(v.clone()).ok();
    match opts.level {
        GraphLevel::File => {
            for e in payload["edges"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(parse_edge)
            {
                println!("  {}", edge_line(&e));
            }
        }
        GraphLevel::Unit => {
            for e in payload["unit_edges"].as_array().into_iter().flatten() {
                println!(
                    "  {} -> {} edges={} prod={} [{}]",
                    e["from"].as_str().unwrap_or(""),
                    e["to"].as_str().unwrap_or(""),
                    count(e, "edges"),
                    count(e, "prod_edges"),
                    if e["declared"].as_bool() == Some(true) {
                        "declared"
                    } else {
                        "undeclared"
                    },
                );
            }
        }
        GraphLevel::Feature => {
            let p = &payload["projection"];
            println!(
                "projection — internal={} hierarchy={} unowned={} declared={} implied={} undeclared={}",
                count(p, "internal"),
                count(p, "hierarchy"),
                count(p, "unowned"),
                count(p, "declared"),
                count(p, "implied"),
                count(p, "undeclared"),
            );
            let edges = payload["feature_edges"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            println!("feature edges ({}):", edges.len());
            for e in &edges {
                println!(
                    "  {} -> {} [{}] prod={} other={}",
                    id_list(&e["from_any_of"]),
                    id_list(&e["to_any_of"]),
                    e["status"].as_str().unwrap_or(""),
                    count(e, "prod_edges"),
                    count(e, "other_edges"),
                );
                let ev: Vec<FileEdge> = e["evidence"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(&parse_edge)
                    .collect();
                let shown = if focused { ev.len() } else { 3 };
                for fe in ev.iter().take(shown) {
                    println!("      {}", edge_line(fe));
                }
                if ev.len() > shown {
                    println!(
                        "      ... {} more: spawn features graph --from {} --to {}",
                        ev.len() - shown,
                        e["from_any_of"][0].as_str().unwrap_or(""),
                        e["to_any_of"][0].as_str().unwrap_or("")
                    );
                }
            }
            print_truth_summary("report", &payload["truth"], None);
        }
    }
}

fn print_findings(truth: &Value, parse_edge: &impl Fn(&Value) -> Option<FileEdge>) {
    for f in truth["findings"].as_array().into_iter().flatten() {
        let names = if f["features"].as_array().is_some_and(|a| !a.is_empty()) {
            id_list(&f["features"])
        } else {
            format!(
                "{} -> {}",
                id_list(&f["from_any_of"]),
                id_list(&f["to_any_of"])
            )
        };
        let mut detail = f["evidence"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(&parse_edge)
            .map_or_else(String::new, |e| format!(": {}", edge_line(&e)));
        if f["suppressed"].is_object() {
            detail = format!(
                "{detail} [suppressed {} undeclarable pairs, {} file edges]",
                count(&f["suppressed"], "total"),
                count(&f["suppressed"], "file_edges")
            );
        }
        println!(
            "  {} {} {names}{detail} (edges={})",
            f["severity"].as_str().unwrap_or(""),
            f["code"].as_str().unwrap_or(""),
            count(f, "evidence_total"),
        );
    }
}

fn slugify_safe_token(raw: &str, fallback: &str) -> String {
    let parts: Vec<String> = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|p| {
            let lo = p.to_ascii_lowercase();
            if CATCHALL_WORDS.split_whitespace().any(|w| w == lo) {
                "component".to_string()
            } else {
                lo
            }
        })
        .collect();
    if parts.is_empty() {
        fallback.to_string()
    } else {
        parts.join("-")
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

fn in_scope_paths(inventory: &[InventoryEntry], boundary: &BoundaryPolicy) -> BTreeSet<String> {
    inventory
        .iter()
        .filter(|e| !e.path.ends_with('/') && match_exclusion(boundary, &e.path).is_none())
        .filter_map(|e| normalize_repo_path(&e.path).ok())
        .collect()
}

struct GenCluster {
    id_seed: String,
    title: String,
    summary: String,
    files: BTreeSet<String>,
}

fn unit_id_seed_and_title(unit_id: &str) -> (String, String) {
    let raw = ["cargo:", "npm:", "py:", "go:"]
        .iter()
        .find_map(|p| unit_id.strip_prefix(p))
        .unwrap_or(unit_id);
    let clean = raw.trim_start_matches('@').replace('/', "-");
    (
        slugify_safe_token(&clean, "unit"),
        format!("{clean} component"),
    )
}

fn insert_cluster(
    clusters: &mut BTreeMap<String, GenCluster>,
    key: String,
    seed: String,
    title: String,
    summary: String,
    path: String,
) {
    clusters
        .entry(key)
        .or_insert_with(|| GenCluster {
            id_seed: seed,
            title,
            summary,
            files: BTreeSet::new(),
        })
        .files
        .insert(path);
}

fn cluster_remaining_paths(
    remaining: Vec<String>,
    src_subdirs: &BTreeSet<String>,
    root_key: Option<&str>,
    clusters: &mut BTreeMap<String, GenCluster>,
) {
    for path in remaining {
        if let Some(rest) = path.strip_prefix("src/")
            && src_subdirs.len() >= 2
            && let Some((sub, _)) = rest.split_once('/')
        {
            insert_cluster(
                clusters,
                format!("src:{sub}"),
                slugify_safe_token(sub, "module"),
                format!("{sub} module"),
                format!("Module capabilities under src/{sub}/."),
                path,
            );
        } else if !path.contains('/') {
            if src_subdirs.len() < 2
                && let Some(rk) = root_key
                && let Some(c) = clusters.get_mut(rk)
            {
                c.files.insert(path);
            } else {
                insert_cluster(
                    clusters,
                    "root:workspace".to_string(),
                    "workspace-config".to_string(),
                    "Workspace configuration".to_string(),
                    "Repository root manifests, build configuration, and top-level docs."
                        .to_string(),
                    path,
                );
            }
        } else {
            let (top, tail) = path.split_once('/').expect("contains /");
            let container = matches!(
                top,
                "crates" | "packages" | "apps" | "services" | "libs" | "modules" | "scripts"
            );
            if container && let Some((sub, _)) = tail.split_once('/') {
                insert_cluster(
                    clusters,
                    format!("dir:{top}/{sub}"),
                    slugify_safe_token(&format!("{top}-{sub}"), "module"),
                    format!("{top}/{sub} module"),
                    format!("Files and automation under {top}/{sub}/."),
                    path,
                );
            } else {
                let label = if top == "docs" { "documentation" } else { top };
                insert_cluster(
                    clusters,
                    format!("dir:{top}"),
                    slugify_safe_token(label, "module"),
                    format!("{top} module"),
                    format!("Cohesive files under {top}/."),
                    path,
                );
            }
        }
    }
}

fn attach_by_affinity(
    unassigned: Vec<String>,
    graph: &CodeGraph,
    clusters: &mut BTreeMap<String, GenCluster>,
    file_to_cluster: &mut BTreeMap<String, String>,
) -> Vec<String> {
    let mut remaining = Vec::new();
    for path in unassigned {
        let mut aff: BTreeMap<String, usize> = BTreeMap::new();
        for e in &graph.edges {
            let nb = if e.from == path {
                &e.to
            } else if e.to == path {
                &e.from
            } else {
                continue;
            };
            if let Some(k) = file_to_cluster.get(nb) {
                *aff.entry(k.clone()).or_default() += if e.scope == Scope::Prod { 3 } else { 1 };
            }
        }
        let top = path.split_once('/').map(|(t, _)| t);
        let companion = top.is_none_or(|d| COMPANION_DIRS.split_whitespace().any(|w| w == d));
        let chosen = aff
            .into_iter()
            .filter(|(k, _)| {
                companion
                    || clusters.get(k).is_some_and(|c| {
                        let tops: BTreeSet<&str> = c
                            .files
                            .iter()
                            .filter_map(|f| f.split_once('/').map(|(t, _)| t))
                            .collect();
                        top.is_none_or(|t| tops.contains(t) || tops.len() < 2)
                    })
            })
            .max_by(|(k1, s1), (k2, s2)| s1.cmp(s2).then_with(|| k2.cmp(k1)))
            .map(|(k, _)| k);
        if let Some(k) = chosen
            && let Some(c) = clusters.get_mut(&k)
        {
            c.files.insert(path.clone());
            file_to_cluster.insert(path, k);
        } else {
            remaining.push(path);
        }
    }
    remaining
}

fn cluster_files_for_generate(in_scope: &BTreeSet<String>, graph: &CodeGraph) -> Vec<GenCluster> {
    let mut clusters: BTreeMap<String, GenCluster> = BTreeMap::new();
    let mut non_root: Vec<&spawn_core::feature_deps::Unit> =
        graph.units.iter().filter(|u| !u.root.is_empty()).collect();
    non_root.sort_by(|a, b| {
        Reverse(a.root.len())
            .cmp(&Reverse(b.root.len()))
            .then_with(|| a.root.cmp(&b.root))
    });
    let root_unit = graph.units.iter().find(|u| u.root.is_empty());
    let src_subdirs: BTreeSet<String> = in_scope
        .iter()
        .filter_map(|p| {
            p.strip_prefix("src/")?
                .split_once('/')
                .map(|(s, _)| s.to_string())
        })
        .collect();
    let root_key = root_unit.map(|u| format!("unit:{}", u.id));
    if let (Some(ru), Some(k)) = (root_unit, root_key.as_deref()) {
        let (seed, title) = unit_id_seed_and_title(&ru.id);
        clusters.insert(
            k.to_string(),
            GenCluster {
                id_seed: seed,
                title,
                summary: format!("Code unit {}.", ru.id),
                files: BTreeSet::new(),
            },
        );
    }
    let (mut file_to_cluster, mut unassigned) = (BTreeMap::new(), Vec::new());
    for path in in_scope {
        if let Some(u) = non_root
            .iter()
            .find(|u| path == &u.root || path.starts_with(&format!("{}/", u.root)))
        {
            let key = format!("unit:{}", u.id);
            let (seed, title) = unit_id_seed_and_title(&u.id);
            insert_cluster(
                &mut clusters,
                key.clone(),
                seed,
                title,
                format!("Code unit {} ({}/).", u.id, u.root),
                path.clone(),
            );
            file_to_cluster.insert(path.clone(), key);
        } else if graph.files.get(path).and_then(|i| i.unit.as_deref())
            == root_unit.map(|u| u.id.as_str())
            && !(path.starts_with("src/") && src_subdirs.len() >= 2)
            && let Some(k) = root_key.as_deref()
        {
            clusters
                .get_mut(k)
                .expect("root unit")
                .files
                .insert(path.clone());
            file_to_cluster.insert(path.clone(), k.to_string());
        } else {
            unassigned.push(path.clone());
        }
    }
    let remaining = attach_by_affinity(unassigned, graph, &mut clusters, &mut file_to_cluster);
    cluster_remaining_paths(remaining, &src_subdirs, root_key.as_deref(), &mut clusters);
    clusters
        .into_values()
        .filter(|c| !c.files.is_empty())
        .collect()
}

fn reaches_in_adj(start: &str, goal: &str, adj: &BTreeMap<String, BTreeSet<String>>) -> bool {
    let (mut seen, mut q) = (BTreeSet::new(), VecDeque::from([start]));
    while let Some(cur) = q.pop_front() {
        if cur == goal {
            return true;
        }
        for next in adj.get(cur).into_iter().flatten() {
            if seen.insert(next.as_str()) {
                q.push_back(next.as_str());
            }
        }
    }
    false
}

fn infer_acyclic_depends(graph: &CodeGraph, registry: &mut FeatureRegistry) {
    let mut cands: Vec<(usize, String, String)> = feature_deps::project(graph, registry)
        .edges
        .into_iter()
        .filter_map(
            |e| match (e.from_any_of.as_slice(), e.to_any_of.as_slice()) {
                ([from], [to]) if e.prod_edges > 0 && from != to => {
                    Some((e.prod_edges, from.clone(), to.clone()))
                }
                _ => None,
            },
        )
        .collect();
    cands.sort_by(|a, b| {
        Reverse(a.0)
            .cmp(&Reverse(b.0))
            .then_with(|| (&a.1, &a.2).cmp(&(&b.1, &b.2)))
    });
    let (mut adj, mut deps_for): (
        BTreeMap<String, BTreeSet<String>>,
        BTreeMap<String, BTreeSet<String>>,
    ) = Default::default();
    for (_, from, to) in cands {
        if !reaches_in_adj(&to, &from, &adj) {
            adj.entry(from.clone()).or_default().insert(to.clone());
            deps_for.entry(from).or_default().insert(to);
        }
    }
    for n in &mut registry.features {
        if let Some(tgts) = deps_for.get(&n.id) {
            n.relations = tgts
                .iter()
                .map(|t| FeatureRelation {
                    kind: RelationKind::DependsOn,
                    target: t.clone(),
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
        .map_err(|e| format!("resolve project root {}: {e}", root.display()))?;
    let inv = collect_inventory(root, &boundary)?;
    let (graph, _) = build_code_graph_from_inventory(root, &boundary, &inv)?;
    let mut in_scope = in_scope_paths(&inv, &boundary);
    if include_registry_file
        && let Ok(rel) = real_registry_path(registry_path).strip_prefix(&canonical_root)
        && let Ok(norm) = normalize_repo_path(&rel.to_string_lossy().replace('\\', "/"))
        && match_exclusion(&boundary, &norm).is_none()
    {
        in_scope.insert(norm);
    }
    let domain_id = format!("domain-{initiative_id}");
    let mut used = BTreeSet::from([domain_id.clone()]);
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
    let mut caps: Vec<FeatureNode> = cluster_files_for_generate(&in_scope, &graph)
        .into_iter()
        .map(|c| {
            let base = format!("cap-{}", c.id_seed);
            let (mut id, mut n) = (base.clone(), 2usize);
            while !used.insert(id.clone()) {
                id = format!("{base}-{n}");
                n += 1;
            }
            FeatureNode {
                id,
                title: c.title,
                kind: FeatureKind::Capability,
                parent: Some(domain_id.clone()),
                summary: c.summary,
                status_note: None,
                files: c.files.into_iter().collect(),
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            }
        })
        .collect();
    caps.sort_by(|a, b| a.id.cmp(&b.id));
    features.extend(caps);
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
    let (flags, root, registry_path) = parse_sub_flags(
        args,
        &["apply", "force", "json"],
        &["root", "registry"],
        None,
    )?;
    let (apply, force, json_out) = (
        flags.switch("apply"),
        flags.switch("force"),
        flags.switch("json"),
    );
    if apply && registry_path.exists() && !force {
        return Err(format!(
            "registry {} already exists; re-run with --force to overwrite",
            registry_path.display()
        ));
    }
    let (registry, graph) = build_generated_registry(&root, &registry_path, apply)?;
    let truth = feature_deps::truth(&graph, &registry, &TruthPolicy::default(), &utc_today());
    let purity = feature_deps::check_purity(&registry, Some(&graph));
    let total_files: usize = registry.features.iter().map(|f| f.files.len()).sum();
    if apply {
        save_registry_atomic(&registry_path, &registry)?;
    }
    if json_out || !apply {
        emit_json(
            "generate output",
            &json!({
                "schema_version": 1, "applied": apply, "dry_run": !apply,
                "root": root.display().to_string(), "registry_path": registry_path.display().to_string(),
                "feature_count": registry.features.len(), "covered_files": total_files,
                "truth_counts": truth.counts, "purity": purity, "registry": registry,
            }),
            None,
            true,
            "",
        )?;
    } else {
        println!(
            "generated {} feature(s) covering {} file(s) at {} (purity errors: {}, truth errors: {})",
            registry.features.len(),
            total_files,
            registry_path.display(),
            purity.counts.error,
            truth.counts.error,
        );
    }
    Ok(0)
}

fn path_tokens(path: &str) -> BTreeSet<String> {
    path.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn dir_cohesion_key(wild: &str, feature: &FeatureNode) -> (bool, usize, usize, usize, usize, bool) {
    let wild_dir = dir_of(wild);
    let wsegs: Vec<&str> = wild_dir.split('/').filter(|s| !s.is_empty()).collect();
    let (mut same, mut max_seg, mut max_hits) = (0usize, 0usize, 0usize);
    for ex in &feature.files {
        let ed = dir_of(ex);
        if ed == wild_dir {
            same += 1;
        }
        let sh = ed
            .split('/')
            .filter(|s| !s.is_empty())
            .zip(wsegs.iter().copied())
            .take_while(|(a, b)| a == b)
            .count();
        if sh > max_seg {
            max_seg = sh;
            max_hits = 1;
        } else if sh == max_seg && sh > 0 {
            max_hits += 1;
        }
    }
    let wt = path_tokens(wild);
    let mut ft = path_tokens(&feature.id);
    ft.extend(path_tokens(&feature.title));
    (
        same > 0,
        max_seg,
        wt.intersection(&ft).count(),
        same,
        max_hits,
        !feature.kind.may_be_root(),
    )
}

fn best_affinity_for_wild(
    wild: &str,
    eligible: &[usize],
    features: &[FeatureNode],
    file_to_features: &BTreeMap<String, BTreeSet<usize>>,
    graph: &CodeGraph,
) -> Option<(usize, usize, Vec<String>)> {
    let mut scores: BTreeMap<usize, (usize, Vec<String>)> = BTreeMap::new();
    for e in &graph.edges {
        let nb = if e.from == wild {
            &e.to
        } else if e.to == wild {
            &e.from
        } else {
            continue;
        };
        let Some(owners) = file_to_features.get(nb) else {
            continue;
        };
        let base = if e.scope == Scope::Prod && !e.kind.is_structural() {
            30
        } else if e.kind.is_structural() {
            20
        } else {
            10
        };
        let w = ((base * 10) / owners.len().max(1)).max(1);
        let desc = format!("{}:{} -> {}", e.from, e.line, e.to);
        for &oi in owners {
            let ent = scores.entry(oi).or_insert_with(|| (0, Vec::new()));
            ent.0 += w;
            if ent.1.len() < feature_deps::EVIDENCE_LIMIT {
                ent.1.push(desc.clone());
            }
        }
    }
    eligible
        .iter()
        .filter_map(|&idx| scores.remove(&idx).map(|(s, ev)| (idx, s, ev)))
        .max_by(|(i1, s1, _), (i2, s2, _)| {
            s1.cmp(s2)
                .then_with(|| {
                    dir_cohesion_key(wild, &features[*i1])
                        .cmp(&dir_cohesion_key(wild, &features[*i2]))
                })
                .then_with(|| features[*i2].id.cmp(&features[*i1].id))
        })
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
        .filter_map(|(i, f)| (f.kind != FeatureKind::Domain).then_some(i))
        .collect();
    if eligible.is_empty() {
        return Err("registry has no non-domain feature node to receive wild files".to_string());
    }
    let mut f2f: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for &i in &eligible {
        for p in &registry.features[i].files {
            if let Ok(norm) = normalize_repo_path(p) {
                f2f.entry(norm).or_default().insert(i);
            }
        }
    }
    let (mut remaining, mut touched, mut assigned) =
        (wild_paths.to_vec(), BTreeSet::new(), Vec::new());
    loop {
        let mut best: Option<(usize, usize, usize, Vec<String>)> = None;
        for (pos, wild) in remaining.iter().enumerate() {
            if let Some((fi, sc, ev)) =
                best_affinity_for_wild(wild, &eligible, &registry.features, &f2f, graph)
            {
                let ck = (sc, dir_cohesion_key(wild, &registry.features[fi]));
                let better = best.as_ref().is_none_or(|(pp, pf, ps, _)| {
                    let pk = (
                        *ps,
                        dir_cohesion_key(&remaining[*pp], &registry.features[*pf]),
                    );
                    ck > pk || (ck == pk && wild < &remaining[*pp])
                });
                if better {
                    best = Some((pos, fi, sc, ev));
                }
            }
        }
        let Some((pos, fi, score, evidence)) = best else {
            break;
        };
        let path = remaining.remove(pos);
        registry.features[fi].files.push(path.clone());
        f2f.entry(path.clone()).or_default().insert(fi);
        touched.insert(fi);
        assigned.push(json!({ "path": path, "feature_id": registry.features[fi].id, "strategy": "code_graph_affinity", "score": score, "evidence": evidence }));
    }
    for path in remaining {
        let fi = *eligible
            .iter()
            .max_by(|&&a, &&b| {
                dir_cohesion_key(&path, &registry.features[a])
                    .cmp(&dir_cohesion_key(&path, &registry.features[b]))
                    .then_with(|| registry.features[b].id.cmp(&registry.features[a].id))
            })
            .expect("eligible non-empty");
        let coh = dir_cohesion_key(&path, &registry.features[fi]);
        registry.features[fi].files.push(path.clone());
        touched.insert(fi);
        assigned.push(json!({
            "path": path, "feature_id": registry.features[fi].id,
            "strategy": if coh.1 > 0 || coh.2 > 0 { "directory_cohesion" } else { "fallback_cohesion" },
            "shared_dir_segments": coh.1, "token_hits": coh.2,
        }));
    }
    for i in touched {
        registry.features[i].files.sort();
        registry.features[i].files.dedup();
    }
    Ok(assigned)
}

fn finding_key(f: &Finding) -> (&'static str, bool, &[String], &[String], &[String]) {
    (
        f.code.as_str(),
        f.waived,
        f.from_any_of.as_slice(),
        f.to_any_of.as_slice(),
        f.features.as_slice(),
    )
}

fn prune_stale_refs(
    updated: &mut FeatureRegistry,
    in_scope: &BTreeSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    let (mut stale_files, mut stale_prov) = (Vec::new(), Vec::new());
    for n in &mut updated.features {
        n.files.retain(|raw| {
            let keep = normalize_repo_path(raw)
                .ok()
                .is_some_and(|norm| in_scope.contains(&norm));
            if !keep {
                stale_files.push(json!({ "feature_id": n.id, "path": raw }));
            }
            keep
        });
        for (field, list) in [
            ("tests", &mut n.provenance.tests),
            ("artifacts", &mut n.provenance.artifacts),
        ] {
            list.retain(|raw| {
                let keep = !looks_like_repo_path(raw)
                    || normalize_repo_path(raw)
                        .ok()
                        .is_some_and(|norm| in_scope.contains(&norm));
                if !keep {
                    stale_prov.push(json!({ "feature_id": n.id, "field": field, "path": raw }));
                }
                keep
            });
        }
    }
    (stale_files, stale_prov)
}

fn cmd_sync(args: &[String]) -> Result<i32, String> {
    let (flags, root, registry_path) = parse_sub_flags(
        args,
        &["apply", "json"],
        &["root", "registry", "policy"],
        None,
    )?;
    let (apply, json_out) = (flags.switch("apply"), flags.switch("json"));
    let registry = load_registry(&registry_path)?;
    let policy = load_optional_truth_policy(flags.get("policy").map(PathBuf::from).as_deref())?;
    let inv = collect_inventory(&root, &registry.boundary)?;
    let (graph, _) = build_code_graph_from_inventory(&root, &registry.boundary, &inv)?;
    let today = utc_today();
    let before_scan = scan_coverage(&registry, &inv, now_ms());
    let before_truth = feature_deps::truth(&graph, &registry, &policy, &today);
    let mut updated = registry.clone();
    let (stale_files, stale_prov) =
        prune_stale_refs(&mut updated, &in_scope_paths(&inv, &registry.boundary));
    let wilds: Vec<String> = before_scan
        .unassociated_files
        .iter()
        .map(|w| w.path.clone())
        .collect();
    let wild_assigned = assign_wild_files_sync(&mut updated, &wilds, &graph)?;
    let consistency = validate_registry(&updated);
    ensure!(
        consistency.is_clean(),
        "synced registry failed validation: {consistency:?}"
    );
    let after_scan = scan_coverage(&updated, &inv, now_ms());
    let after_truth = feature_deps::truth(&graph, &updated, &policy, &today);
    let purity = feature_deps::check_purity(&updated, Some(&graph));
    let bkeys: BTreeSet<_> = before_truth.findings.iter().map(finding_key).collect();
    let akeys: BTreeSet<_> = after_truth.findings.iter().map(finding_key).collect();
    let added: Vec<&Finding> = after_truth
        .findings
        .iter()
        .filter(|f| !bkeys.contains(&finding_key(f)))
        .collect();
    let resolved: Vec<&Finding> = before_truth
        .findings
        .iter()
        .filter(|f| !akeys.contains(&finding_key(f)))
        .collect();
    let truth_deltas = json!({
        "before_counts": before_truth.counts, "after_counts": after_truth.counts,
        "added_count": added.len(), "resolved_count": resolved.len(),
        "added_findings": added, "resolved_findings": resolved,
    });
    let changed = updated != registry;
    if apply && changed {
        save_registry_atomic(&registry_path, &updated)?;
    }
    if json_out {
        emit_json(
            "sync report",
            &json!({
                "schema_version": 1, "applied": apply && changed, "dry_run": !apply, "changed": changed,
                "root": root.display().to_string(), "registry_path": registry_path.display().to_string(),
                "counts_before": before_scan.counts, "counts_after": after_scan.counts,
                "stale_removed": stale_files, "stale_provenance_removed": stale_prov,
                "wild_assigned": wild_assigned, "truth_deltas": truth_deltas, "purity": purity,
            }),
            None,
            true,
            "",
        )?;
    } else {
        println!(
            "features sync ({}) — changed={} stale_removed={} wild_assigned={} after_wild={} after_stale={} truth_added={} truth_resolved={} purity_errors={}",
            if apply { "apply" } else { "dry-run" },
            changed,
            stale_files.len() + stale_prov.len(),
            wild_assigned.len(),
            after_scan.counts.unassociated_wild,
            after_scan.counts.stale_references,
            added.len(),
            resolved.len(),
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
