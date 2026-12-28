//! IO adapter, CLI subcommand (`spawn features`), HTTP payload builders for
//! feature-map coverage/unassociated-file scanning, and read-only code graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::feature_coverage::{
    AssociationUpdate, BoundaryPolicy, CompiledBoundary, FeatureKind, FeatureProvenance,
    FeatureRegistry, FeatureRelation, InventoryEntry, SCHEMA_VERSION, ScanReport, associate_file,
    scan_coverage,
};
use spawn_core::feature_deps::{
    self, CodeGraph, Diagnostic, DiagnosticCode, FileEdge, Finding, PurityReport, TruthPolicy,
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

pub(crate) const USAGE: &str = "\
usage: spawn features scan|check [--root <dir>] [--registry <file>] [--json]
       scan options: [--snapshot] [--out <file>]
       check options: [--deps report|enforce] [--purity report|enforce] [--policy <file>] [--gate <dir>]
       spawn features associate --path <file> --feature <id> [--feature <id>]... [--root <dir>] [--registry <file>] [--json]
       additional subcommands:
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
        "landings" => cmd_landings(rest),
        "truth" => cmd_truth(rest),
        "priority" => crate::feature_priority::cmd_priority(rest),
        "verify" => crate::feature_verify::cmd_verify(rest),
        "observe" => crate::feature_observe::cmd_observe(rest),
        "probe" => crate::feature_observe::cmd_probe(rest),
        other => Err(format!(
            "unknown features subcommand {other:?}; expected scan, check, associate, landings, truth, priority, verify, observe, or probe"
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

fn print_truth_summary(label: &str, truth: &Value, enforced: usize) {
    let bc = &truth["counts"]["by_code"];
    println!(
        "dependency truth ({label}) — under_declared={} implied={} test_only={} ghost={} inverted={} unverifiable={} cycles={} waived={} enforced_violations={enforced}",
        count(bc, "under_declared"),
        count(bc, "implied_only"),
        count(bc, "test_only_undeclared"),
        count(bc, "ghost"),
        count(bc, "inverted"),
        count(bc, "unverifiable"),
        count(bc, "static_cycle"),
        count(&truth["counts"], "waived"),
    );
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
            print_truth_summary(deps.as_str(), &json!(tr), enforced.len());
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
    fn code_graph_deps_purity_go_and_cli_check_contracts() {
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

        // Symlink escaping to excluded/secret file is never followed by build_code_graph.
        fs::create_dir_all(p.0.join("core/secrets")).unwrap();
        fs::write(
            p.0.join("core/secrets/k.rs"),
            "pub fn leaked_secret_fn() {}\n",
        )
        .unwrap();
        symlink("../secrets/k.rs", p.0.join("core/src/link.rs")).unwrap();
        let (cg, _) = build_code_graph(&p.0, &reg.boundary).unwrap();
        assert!(
            !serde_json::to_string(&cg)
                .unwrap()
                .contains("leaked_secret")
        );
        let _ = fs::remove_file(p.0.join("core/src/link.rs"));
        let _ = fs::remove_dir_all(p.0.join("core/secrets"));

        // CLI check: deps report/enforce, purity enforce, bogus mode.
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
        let (go_graph, _) =
            build_code_graph(&gp.0, &BoundaryPolicy::default_generic_boundary("node")).unwrap();
        assert_eq!(go_graph.units[0].id, "go:github.com/acme/node");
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
