//! `spawn storage`: pure-D6 operational CLI (`reconcile`, `gc`, `verify-bundle`) and `.gc-fence` binding.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use spawn_cas::{CAS_MARKER, DEFAULT_PERSISTENT_GC_GRACE, GcFenceBinding};
use spawn_host::{
    BundleDrillReport, CasMerkleStore, D6RefKind, GcFenceStatus, GitBorderAdapter,
    LocalOnlyLargeFile, ReconcileReport, RefLedger, bind_store_gc_fence, check_gc_fence,
    reconcile_refs_journal, run_persistent_gc_for_ledger, verify_bundle_snapshot_roundtrip,
};
use spawn_postgres::PostgresStore;

use crate::config::{D6RuntimeConfig, Flags, env_value, open_store};
use crate::sources::PostgresRefLedger;

/// Usage lines for `spawn storage` (`main`'s help tests check these verbatim).
pub(crate) const USAGE: &str = "\
usage: spawn storage reconcile [--root <dir>] [--cas-dir <dir>] [--reason <prefix>] [--json]
       spawn storage gc [--root <dir>] [--cas-dir <dir>] [--grace-secs <secs>] [--json]
       spawn storage verify-bundle --bundle <output-path> [--project <name>] [--repo <bare repo>] [--root <dir>] [--cas-dir <dir>] [--json]";

const JSON_ONLY_SWITCHES: &[&str] = &["json"];
const RECONCILE_ALLOWED_FLAGS: &[&str] = &["root", "cas-dir", "reason", "json"];
const GC_ALLOWED_FLAGS: &[&str] = &["root", "cas-dir", "grace-secs", "json"];
const VERIFY_BUNDLE_ALLOWED_FLAGS: &[&str] =
    &["bundle", "project", "repo", "root", "cas-dir", "json"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum StorageCommand {
    Reconcile(ReconcileArgs),
    Gc(GcArgs),
    VerifyBundle(VerifyBundleArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReconcileArgs {
    cas_dir: PathBuf,
    reason_prefix: String,
    json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GcArgs {
    cas_dir: PathBuf,
    grace: Duration,
    json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BundleRepoArg {
    None,
    FromEnv(PathBuf),
    Explicit(PathBuf),
}

impl BundleRepoArg {
    fn path(&self) -> Option<&Path> {
        match self {
            Self::None => None,
            Self::FromEnv(path) | Self::Explicit(path) => Some(path.as_path()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifyBundleArgs {
    cas_dir: PathBuf,
    bundle_path: PathBuf,
    project: Option<String>,
    repo: BundleRepoArg,
    json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ReconcileCliReport {
    schema_version: u32,
    action: &'static str,
    cas_dir: String,
    reason_prefix: String,
    entries_considered: usize,
    entries_replayed: usize,
    already_applied: usize,
    last_journal_seq: u64,
    pg_latest_ref_seq_before: u64,
    pg_latest_ref_seq_after: u64,
    last_ledger_seq: u64,
    gc_fence_aligned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct GcCliReport {
    schema_version: u32,
    action: &'static str,
    cas_dir: String,
    grace_secs: u64,
    pg_latest_ref_seq: u64,
    roots: usize,
    reachable_objects: usize,
    deleted_objects: Vec<String>,
    deleted_object_count: usize,
    deleted_chunk_indices: Vec<String>,
    deleted_chunk_index_count: usize,
    deferred_objects: usize,
    deferred_chunk_indices: usize,
    freed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct BundleRefView {
    snapshot: String,
    git_oid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LocalOnlyLargeFileView {
    snapshot: String,
    path: String,
    digest: String,
    size: u64,
}

impl From<&LocalOnlyLargeFile> for LocalOnlyLargeFileView {
    fn from(item: &LocalOnlyLargeFile) -> Self {
        Self {
            snapshot: item.snapshot.to_string(),
            path: item.path.shown(),
            digest: item.digest.to_string(),
            size: item.size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct VerifyBundleCliReport {
    schema_version: u32,
    action: &'static str,
    ok: bool,
    project: String,
    cas_dir: String,
    bundle_path: String,
    bundle_bytes: u64,
    snapshots_verified: usize,
    refs_verified_count: usize,
    refs_verified: BTreeMap<String, BundleRefView>,
    local_only_large_files: Vec<LocalOnlyLargeFileView>,
    missing_local_only_large_files: Vec<LocalOnlyLargeFileView>,
}

/// Entrypoint for `spawn storage ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match parse_storage_command(rest)? {
        StorageCommand::Reconcile(args) => run_reconcile(&args),
        StorageCommand::Gc(args) => run_gc(&args),
        StorageCommand::VerifyBundle(args) => run_verify_bundle(&args),
    }
}

/// Bind `<cas_root>/.gc-fence` on fresh D6 roots (idempotent for matching DB identity)
/// and assert PostgreSQL ref log sequence is not behind `refs.journal`.
pub(crate) fn ensure_store_gc_fence_bound(
    store: &CasMerkleStore,
    pg: &PostgresStore,
) -> Result<GcFenceStatus, String> {
    let (live_binding, pg_seq) = live_gc_binding(pg)?;
    bind_store_gc_fence(store, &live_binding).map_err(|e| format!("bind .gc-fence: {e}"))?;
    check_gc_fence(store, &live_binding, pg_seq).map_err(|e| format!("GC fence check failed: {e}"))
}

fn parse_storage_command(rest: &[String]) -> Result<StorageCommand, String> {
    let Some((sub, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match sub.as_str() {
        "reconcile" => parse_reconcile_args(tail).map(StorageCommand::Reconcile),
        "gc" => parse_gc_args(tail).map(StorageCommand::Gc),
        "verify-bundle" => parse_verify_bundle_args(tail).map(StorageCommand::VerifyBundle),
        _ => Err(format!("unknown storage subcommand {sub}\n{USAGE}")),
    }
}

fn parse_allowed_flags(
    args: &[String],
    switches: &[&str],
    allowed: &[&str],
) -> Result<Flags, String> {
    let flags = Flags::parse_with_switches(args, switches).map_err(|e| format!("{e}\n{USAGE}"))?;
    for name in flags.names() {
        if !allowed.contains(&name) {
            return Err(format!("unknown flag --{name}\n{USAGE}"));
        }
    }
    Ok(flags)
}

fn parse_non_empty_flag(flags: &Flags, name: &str) -> Result<Option<String>, String> {
    match flags.get(name) {
        Some(value) if value.trim().is_empty() => Err(format!("--{name} must not be empty")),
        other => Ok(other),
    }
}

fn parse_u64_flag(flags: &Flags, name: &str) -> Result<Option<u64>, String> {
    let Some(raw) = parse_non_empty_flag(flags, name)? else {
        return Ok(None);
    };
    let value = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("--{name} must be a non-negative integer, got {raw:?}"))?;
    Ok(Some(value))
}

fn ensure_existing_dir_not_symlink(path: &Path, label: &str) -> Result<(), String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("{label} {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{label} must not be a symlink: {}", path.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{label} is not a directory: {}", path.display()));
    }
    Ok(())
}

fn normalize_cas_dir(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("cas dir must not be a symlink: {}", path.display()));
            }
            if !meta.is_dir() {
                return Err(format!("cas dir is not a directory: {}", path.display()));
            }
            fs::canonicalize(path).map_err(|e| format!("resolve cas dir {}: {e}", path.display()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if path.is_absolute() {
                Ok(path.to_path_buf())
            } else {
                let cwd =
                    std::env::current_dir().map_err(|e| format!("read current directory: {e}"))?;
                Ok(cwd.join(path))
            }
        }
        Err(err) => Err(format!("stat cas dir {}: {err}", path.display())),
    }
}

fn normalize_repo_path(path: &Path) -> Result<PathBuf, String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "bare repo path must not be a symlink: {}",
                path.display()
            ));
        }
        return fs::canonicalize(path)
            .map_err(|e| format!("resolve bare repo {}: {e}", path.display()));
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd = std::env::current_dir().map_err(|e| format!("read current directory: {e}"))?;
        Ok(cwd.join(path))
    }
}

fn resolve_cas_dir_from_flags(flags: &Flags) -> Result<PathBuf, String> {
    let validated_root = if let Some(root_raw) = parse_non_empty_flag(flags, "root")? {
        let root_path = PathBuf::from(&root_raw);
        ensure_existing_dir_not_symlink(&root_path, "workspace root")?;
        Some(spawn_host::canonical_root(&root_path))
    } else {
        None
    };

    if let Some(explicit) = parse_non_empty_flag(flags, "cas-dir")? {
        return normalize_cas_dir(Path::new(&explicit));
    }

    let cfg = D6RuntimeConfig::from_env()?;
    if let Some(env_cas) = cfg.cas_dir {
        return normalize_cas_dir(&env_cas);
    }

    let root = if let Some(root) = validated_root {
        root
    } else if let Some(env_root) = env_value("SPAWN_WORKSPACE_ROOT") {
        let root_path = PathBuf::from(&env_root);
        ensure_existing_dir_not_symlink(&root_path, "workspace root")?;
        spawn_host::canonical_root(&root_path)
    } else {
        return Err(
            "missing CAS location: pass --cas-dir <dir>, --root <dir>, or set SPAWN_D6_CAS_DIR / SPAWN_WORKSPACE_ROOT"
                .to_string(),
        );
    };
    Ok(cfg.effective_cas_dir(&root))
}

fn is_macos_root_system_symlink(cur: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let expected = match cur.to_str() {
            Some("/var") => Some("private/var"),
            Some("/tmp") => Some("private/tmp"),
            Some("/etc") => Some("private/etc"),
            _ => None,
        };
        if let Some(target) = expected {
            return fs::read_link(cur)
                .ok()
                .is_some_and(|link| link == Path::new(target));
        }
    }
    let _ = cur;
    false
}

fn absolutize_and_normalize_existing(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("read current directory: {e}"))?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

fn resolve_path_via_existing_ancestor(path: &Path) -> Result<PathBuf, String> {
    let normalized = absolutize_and_normalize_existing(path)?;
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();
    loop {
        match fs::symlink_metadata(cursor) {
            Ok(_) => {
                let mut resolved = fs::canonicalize(cursor)
                    .map_err(|e| format!("canonicalize {}: {e}", cursor.display()))?;
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name() else {
                    return Ok(normalized);
                };
                suffix.push(name.to_os_string());
                let Some(parent) = cursor.parent() else {
                    return Ok(normalized);
                };
                cursor = parent;
            }
            Err(err) => return Err(format!("stat {}: {err}", cursor.display())),
        }
    }
}

fn walk_bundle_components_no_symlink(abs: &Path) -> Result<PathBuf, String> {
    walk_bundle_components_no_symlink_with(abs, is_macos_root_system_symlink)
}

fn walk_bundle_components_no_symlink_with(
    abs: &Path,
    is_allowed_system_symlink: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let components: Vec<Component<'_>> = abs.components().collect();
    let mut cur = PathBuf::new();
    let mut missing_seen = false;
    for (idx, comp) in components.iter().enumerate() {
        match comp {
            Component::Prefix(prefix) => cur.push(prefix.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if missing_seen {
                    return Err(format!(
                        "bundle output path must not traverse '..' through non-existent directory: {}",
                        abs.display()
                    ));
                }
                if !cur.pop() {
                    return Err(format!(
                        "invalid bundle output parent path: {}",
                        abs.display()
                    ));
                }
            }
            Component::Normal(part) => {
                cur.push(part);
                if missing_seen {
                    continue;
                }
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        let has_more = idx + 1 < components.len();
                        if meta.file_type().is_symlink() {
                            if !is_allowed_system_symlink(&cur) {
                                return Err(format!(
                                    "bundle output path must not traverse or point to a symlink: {}",
                                    cur.display()
                                ));
                            }
                            if has_more {
                                let target_meta = fs::metadata(&cur).map_err(|err| {
                                    format!("stat bundle path {}: {err}", cur.display())
                                })?;
                                if !target_meta.is_dir() {
                                    return Err(format!(
                                        "bundle parent is not a directory: {}",
                                        cur.display()
                                    ));
                                }
                            }
                            continue;
                        }
                        if has_more && !meta.is_dir() {
                            return Err(format!(
                                "bundle parent is not a directory: {}",
                                cur.display()
                            ));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        missing_seen = true;
                    }
                    Err(err) => return Err(format!("stat bundle path {}: {err}", cur.display())),
                }
            }
        }
    }
    Ok(cur)
}

fn reject_bundle_target_if_exists(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                Err(format!(
                    "bundle path must not be a symlink: {}",
                    path.display()
                ))
            } else if meta.is_dir() {
                Err(format!("bundle path is a directory: {}", path.display()))
            } else {
                Err(format!(
                    "bundle output path already exists (refusing to overwrite): {}",
                    path.display()
                ))
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("stat bundle path {}: {err}", path.display())),
    }
}

fn validate_bundle_output_path(
    raw: &Path,
    cas_dir: &Path,
    forbidden_repos: &[&Path],
) -> Result<PathBuf, String> {
    let raw_bytes = raw.as_os_str().as_encoded_bytes();
    if raw.as_os_str().is_empty()
        || raw_bytes.contains(&0)
        || raw_bytes.ends_with(b"/")
        || raw_bytes.ends_with(b"\\")
        || !matches!(raw.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(format!(
            "bundle output path must name a file: {}",
            raw.display()
        ));
    }

    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("read current directory: {e}"))?
            .join(raw)
    };
    let walked = walk_bundle_components_no_symlink(&abs)?;
    let resolved = resolve_path_via_existing_ancestor(&walked)?;
    reject_bundle_target_if_exists(&resolved)?;

    let resolved_cas = resolve_path_via_existing_ancestor(cas_dir)?;
    if resolved == resolved_cas || resolved.starts_with(&resolved_cas) {
        return Err(format!(
            "refusing to write bundle inside CAS directory {}: {}",
            resolved_cas.display(),
            resolved.display()
        ));
    }
    for repo in forbidden_repos {
        let resolved_repo = resolve_path_via_existing_ancestor(repo)?;
        if resolved == resolved_repo || resolved.starts_with(&resolved_repo) {
            return Err(format!(
                "refusing to write bundle inside bare repo {}: {}",
                resolved_repo.display(),
                resolved.display()
            ));
        }
    }

    Ok(resolved)
}

fn parse_reconcile_args(args: &[String]) -> Result<ReconcileArgs, String> {
    let flags = parse_allowed_flags(args, JSON_ONLY_SWITCHES, RECONCILE_ALLOWED_FLAGS)?;
    let cas_dir = resolve_cas_dir_from_flags(&flags)?;
    let reason_prefix =
        parse_non_empty_flag(&flags, "reason")?.unwrap_or_else(|| "cli:reconcile".to_string());
    Ok(ReconcileArgs {
        cas_dir,
        reason_prefix,
        json: flags.switch("json"),
    })
}

fn parse_gc_args(args: &[String]) -> Result<GcArgs, String> {
    let flags = parse_allowed_flags(args, JSON_ONLY_SWITCHES, GC_ALLOWED_FLAGS)?;
    let cas_dir = resolve_cas_dir_from_flags(&flags)?;
    let grace = match parse_u64_flag(&flags, "grace-secs")? {
        Some(0) => {
            return Err(
                "--grace-secs must be at least 1 (0 risks deleting objects before ref update)"
                    .to_string(),
            );
        }
        Some(secs) => Duration::from_secs(secs),
        None => DEFAULT_PERSISTENT_GC_GRACE,
    };
    Ok(GcArgs {
        cas_dir,
        grace,
        json: flags.switch("json"),
    })
}

fn parse_verify_bundle_args(args: &[String]) -> Result<VerifyBundleArgs, String> {
    let flags = parse_allowed_flags(args, JSON_ONLY_SWITCHES, VERIFY_BUNDLE_ALLOWED_FLAGS)?;
    let cas_dir = resolve_cas_dir_from_flags(&flags)?;
    let bundle_raw = parse_non_empty_flag(&flags, "bundle")?
        .ok_or_else(|| format!("--bundle <output-path> is required\n{USAGE}"))?;
    let project = parse_non_empty_flag(&flags, "project")?;
    let explicit_repo = parse_non_empty_flag(&flags, "repo")?;
    let repo = match explicit_repo {
        Some(value) => BundleRepoArg::Explicit(normalize_repo_path(Path::new(&value))?),
        None if project.is_none() => match env_value("SPAWN_REPO") {
            Some(value) if value.trim().is_empty() => {
                return Err("--repo must not be empty".to_string());
            }
            Some(value) => BundleRepoArg::FromEnv(normalize_repo_path(Path::new(&value))?),
            None => BundleRepoArg::None,
        },
        None => BundleRepoArg::None,
    };
    let forbidden_repos: Vec<&Path> = repo.path().into_iter().collect();
    let bundle_path =
        validate_bundle_output_path(Path::new(&bundle_raw), &cas_dir, &forbidden_repos)?;

    Ok(VerifyBundleArgs {
        cas_dir,
        bundle_path,
        project,
        repo,
        json: flags.switch("json"),
    })
}

fn cas_is_initialized(cas_dir: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(cas_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "cas dir must not be a symlink: {}",
                    cas_dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!("cas dir is not a directory: {}", cas_dir.display()));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("stat cas dir {}: {err}", cas_dir.display())),
    }
    let marker = cas_dir.join(CAS_MARKER);
    match fs::symlink_metadata(&marker) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "CAS marker must not be a symlink: {}",
                    marker.display()
                ));
            }
            Ok(meta.is_file())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("stat CAS marker {}: {err}", marker.display())),
    }
}

fn live_gc_binding(pg: &PostgresStore) -> Result<(GcFenceBinding, u64), String> {
    let ident = pg
        .database_identity()
        .map_err(|e| format!("query PostgreSQL database identity: {e}"))?;
    let seq = pg
        .latest_ref_log_seq()
        .map_err(|e| format!("query latest spawn_ref_log seq: {e}"))?;
    Ok((
        GcFenceBinding {
            db_system_id: ident.db_system_id,
            db_oid: ident.db_oid,
            schema_name: ident.schema_name,
        },
        seq,
    ))
}

fn require_bound_cas_identity(
    cas_dir: &Path,
    pg: &PostgresStore,
    action: &str,
) -> Result<(CasMerkleStore, GcFenceBinding, u64), String> {
    if !cas_is_initialized(cas_dir)? {
        return Err(format!(
            "CAS store is not initialized in {}; refusing {action}",
            cas_dir.display()
        ));
    }
    let (live_binding, pg_latest_ref_seq) = live_gc_binding(pg)?;
    let store = CasMerkleStore::open(cas_dir)
        .map_err(|e| format!("open CAS store {}: {e}", cas_dir.display()))?;
    let Some(bound) = store
        .cas()
        .read_gc_fence()
        .map_err(|e| format!("read .gc-fence: {e}"))?
    else {
        return Err(format!(
            "CAS store {} has no .gc-fence binding; refusing {action}",
            cas_dir.display()
        ));
    };
    if bound != live_binding {
        return Err(format!(
            "GC fence check failed before {action}: CAS .gc-fence ({}:{}:{}) does not match live PostgreSQL ({}:{}:{})",
            bound.db_system_id,
            bound.db_oid,
            bound.schema_name,
            live_binding.db_system_id,
            live_binding.db_oid,
            live_binding.schema_name
        ));
    }
    Ok((store, live_binding, pg_latest_ref_seq))
}

fn require_bound_checked_cas_for(
    cas_dir: &Path,
    pg: &PostgresStore,
    action: &str,
) -> Result<(CasMerkleStore, GcFenceBinding, u64), String> {
    let (store, live_binding, pg_latest_ref_seq) = require_bound_cas_identity(cas_dir, pg, action)?;
    check_gc_fence(&store, &live_binding, pg_latest_ref_seq)
        .map_err(|e| format!("GC fence check failed before {action}: {e}"))?;
    Ok((store, live_binding, pg_latest_ref_seq))
}

fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(value).map_err(|e| format!("serialize JSON report: {e}"))?;
    println!("{text}");
    Ok(())
}

fn execute_reconcile(
    args: &ReconcileArgs,
    pg: &Arc<PostgresStore>,
) -> Result<ReconcileCliReport, String> {
    let (store, _, pg_latest_ref_seq_before) =
        require_bound_cas_identity(&args.cas_dir, pg, "reconcile")?;
    let ledger = PostgresRefLedger::new(Arc::clone(pg));
    let report: ReconcileReport = reconcile_refs_journal(
        &store,
        &ledger,
        pg_latest_ref_seq_before,
        &args.reason_prefix,
    )
    .map_err(|e| format!("reconcile refs.journal failed: {e}"))?;
    let (_, pg_latest_ref_seq_after) = live_gc_binding(pg)?;
    Ok(ReconcileCliReport {
        schema_version: 1,
        action: "reconcile",
        cas_dir: args.cas_dir.to_string_lossy().into_owned(),
        reason_prefix: args.reason_prefix.clone(),
        entries_considered: report.entries_considered,
        entries_replayed: report.entries_replayed,
        already_applied: report.already_applied,
        last_journal_seq: report.last_journal_seq,
        pg_latest_ref_seq_before,
        pg_latest_ref_seq_after,
        last_ledger_seq: report.last_ledger_seq,
        gc_fence_aligned: pg_latest_ref_seq_after >= report.last_journal_seq,
    })
}

fn reconcile_exit_code_and_error(report: &ReconcileCliReport) -> (i32, Option<String>) {
    if report.gc_fence_aligned {
        (0, None)
    } else {
        (
            1,
            Some(format!(
                "reconcile incomplete: PostgreSQL ref log seq {} still trails refs.journal seq {} (gc_fence_aligned=false); GC will refuse until PG catches up",
                report.pg_latest_ref_seq_after, report.last_journal_seq
            )),
        )
    }
}

fn run_reconcile(args: &ReconcileArgs) -> Result<i32, String> {
    let pg = Arc::new(open_store()?);
    let report = execute_reconcile(args, &pg)?;
    if args.json {
        print_json(&report)?;
    } else {
        println!(
            "spawn storage reconcile: cas_dir={} replayed={}/{} already_applied={} pg_seq={}->{} journal_seq={} aligned={}",
            report.cas_dir,
            report.entries_replayed,
            report.entries_considered,
            report.already_applied,
            report.pg_latest_ref_seq_before,
            report.pg_latest_ref_seq_after,
            report.last_journal_seq,
            report.gc_fence_aligned
        );
    }
    let (code, err_msg) = reconcile_exit_code_and_error(&report);
    if let Some(msg) = err_msg {
        eprintln!("spawn storage reconcile: {msg}");
    }
    Ok(code)
}

fn execute_gc(args: &GcArgs, pg: &Arc<PostgresStore>) -> Result<GcCliReport, String> {
    if args.grace < Duration::from_secs(1) {
        return Err("--grace-secs must be at least 1".to_string());
    }
    let (store, live_binding, pg_latest_ref_seq) =
        require_bound_checked_cas_for(&args.cas_dir, pg, "gc")?;
    let ledger = PostgresRefLedger::new(Arc::clone(pg));
    let report = run_persistent_gc_for_ledger(
        &store,
        &ledger,
        &live_binding,
        pg_latest_ref_seq,
        args.grace,
    )
    .map_err(|e| format!("persistent GC failed: {e}"))?;
    let deleted_objects: Vec<String> = report
        .deleted_objects
        .iter()
        .map(ToString::to_string)
        .collect();
    let deleted_chunk_indices: Vec<String> = report
        .deleted_chunk_indices
        .iter()
        .map(ToString::to_string)
        .collect();
    Ok(GcCliReport {
        schema_version: 1,
        action: "gc",
        cas_dir: args.cas_dir.to_string_lossy().into_owned(),
        grace_secs: args.grace.as_secs(),
        pg_latest_ref_seq,
        roots: report.roots,
        reachable_objects: report.reachable_objects,
        deleted_object_count: deleted_objects.len(),
        deleted_objects,
        deleted_chunk_index_count: deleted_chunk_indices.len(),
        deleted_chunk_indices,
        deferred_objects: report.deferred_objects,
        deferred_chunk_indices: report.deferred_chunk_indices,
        freed_bytes: report.freed_bytes,
    })
}

fn run_gc(args: &GcArgs) -> Result<i32, String> {
    let pg = Arc::new(open_store()?);
    let report = execute_gc(args, &pg)?;
    if args.json {
        print_json(&report)?;
    } else {
        println!(
            "spawn storage gc: cas_dir={} roots={} reachable={} deleted_objects={} deleted_chunk_indices={} deferred_objects={} deferred_chunk_indices={} freed_bytes={} grace_secs={}",
            report.cas_dir,
            report.roots,
            report.reachable_objects,
            report.deleted_object_count,
            report.deleted_chunk_index_count,
            report.deferred_objects,
            report.deferred_chunk_indices,
            report.freed_bytes,
            report.grace_secs
        );
    }
    Ok(0)
}

struct StagedBundleDirGuard(PathBuf);

impl Drop for StagedBundleDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_bundle_stage_dir(
    parent: &Path,
) -> Result<(StagedBundleDirGuard, PathBuf), String> {
    let rng = SystemRandom::new();
    let pid = std::process::id();
    for _attempt in 0..16 {
        let mut nonce = [0_u8; 16];
        rng.fill(&mut nonce)
            .map_err(|_| "generate random nonce for verify-bundle staging directory".to_string())?;
        let mut hex = String::with_capacity(32);
        for byte in nonce {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
        }
        let stage_dir = parent.join(format!(".verify-bundle-{pid}-{hex}.d"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&stage_dir) {
            Ok(()) => {
                let staged_bundle = stage_dir.join("bundle.tmp");
                return Ok((StagedBundleDirGuard(stage_dir), staged_bundle));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "create exclusive bundle staging directory {}: {err}",
                    stage_dir.display()
                ));
            }
        }
    }
    Err(format!(
        "exhausted retries creating exclusive bundle staging directory in {}",
        parent.display()
    ))
}

fn resolve_bundle_project_and_repos(
    args: &VerifyBundleArgs,
    ledger: &PostgresRefLedger,
) -> Result<(String, Vec<PathBuf>), String> {
    let mut forbidden: Vec<PathBuf> = args
        .repo
        .path()
        .into_iter()
        .map(Path::to_path_buf)
        .collect();
    if let Some(project) = &args.project {
        let proj_path = Path::new(project);
        if proj_path.join("HEAD").is_file()
            && proj_path.join("objects").is_dir()
            && !forbidden.iter().any(|p| p == proj_path)
        {
            forbidden.push(proj_path.to_path_buf());
        }
        return Ok((project.clone(), forbidden));
    }
    if let Some(repo) = args.repo.path() {
        return Ok((repo.to_string_lossy().into_owned(), forbidden));
    }
    let rows = ledger
        .list_refs(None)
        .map_err(|e| format!("list ledger refs for verify-bundle: {e}"))?;
    let mut projects = BTreeSet::new();
    for row in rows {
        if row.kind != D6RefKind::Wip {
            projects.insert(row.project);
        }
    }
    let project_count = projects.len();
    if project_count == 1
        && let Some(only) = projects.into_iter().next()
    {
        return Ok((only, forbidden));
    }
    Err(format!(
        "missing --project <name> (or --repo <bare repo>; found {project_count} non-WIP project(s) in RefLedger)",
    ))
}

fn publish_bundle_create_new(staged: &Path, dest: &Path) -> Result<(), String> {
    match fs::hard_link(staged, dest) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(format!(
            "bundle output path already exists (refusing to overwrite): {}",
            dest.display()
        )),
        Err(link_err) => {
            reject_bundle_target_if_exists(dest)?;
            let mut out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest)
                .map_err(|open_err| {
                    if open_err.kind() == io::ErrorKind::AlreadyExists {
                        format!(
                            "bundle output path already exists (refusing to overwrite): {}",
                            dest.display()
                        )
                    } else {
                        format!(
                            "publish bundle {} (hard_link failed: {link_err}): {open_err}",
                            dest.display()
                        )
                    }
                })?;
            let copy_res = File::open(staged)
                .and_then(|mut src| io::copy(&mut src, &mut out_file))
                .and_then(|_| out_file.sync_all());
            drop(out_file);
            if let Err(err) = copy_res {
                let _ = fs::remove_file(dest);
                return Err(format!("copy verified bundle to {}: {err}", dest.display()));
            }
            Ok(())
        }
    }
}

fn build_verify_bundle_cli_report(
    cas_dir: &Path,
    report: BundleDrillReport,
) -> VerifyBundleCliReport {
    let refs_verified: BTreeMap<String, BundleRefView> = report
        .refs_verified
        .iter()
        .map(|(git_ref, (snap, oid))| {
            (
                git_ref.clone(),
                BundleRefView {
                    snapshot: snap.to_string(),
                    git_oid: oid.to_hex(),
                },
            )
        })
        .collect();
    VerifyBundleCliReport {
        schema_version: 1,
        action: "verify_bundle",
        ok: true,
        project: report.project,
        cas_dir: cas_dir.to_string_lossy().into_owned(),
        bundle_path: report.bundle_path.to_string_lossy().into_owned(),
        bundle_bytes: report.bundle_bytes,
        snapshots_verified: report.snapshots_verified,
        refs_verified_count: refs_verified.len(),
        refs_verified,
        local_only_large_files: report
            .local_only_large_files
            .iter()
            .map(LocalOnlyLargeFileView::from)
            .collect(),
        missing_local_only_large_files: report
            .missing_local_only_large_files
            .iter()
            .map(LocalOnlyLargeFileView::from)
            .collect(),
    }
}

fn execute_verify_bundle(
    args: &VerifyBundleArgs,
    pg: &Arc<PostgresStore>,
) -> Result<VerifyBundleCliReport, String> {
    let (store, _, _) = require_bound_checked_cas_for(&args.cas_dir, pg, "verify-bundle")?;
    let ledger = PostgresRefLedger::new(Arc::clone(pg));
    let (project, forbidden_repos) = resolve_bundle_project_and_repos(args, &ledger)?;
    let forbidden_refs: Vec<&Path> = forbidden_repos.iter().map(PathBuf::as_path).collect();
    let validated_target =
        validate_bundle_output_path(&args.bundle_path, &args.cas_dir, &forbidden_refs)?;
    let parent = validated_target.parent().ok_or_else(|| {
        format!(
            "bundle output path has no parent directory: {}",
            validated_target.display()
        )
    })?;
    let file_name = validated_target.file_name().ok_or_else(|| {
        format!(
            "bundle output path has no file name: {}",
            validated_target.display()
        )
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("create bundle directory {}: {e}", parent.display()))?;
    ensure_existing_dir_not_symlink(parent, "bundle parent")?;
    let canon_parent = fs::canonicalize(parent)
        .map_err(|e| format!("canonicalize bundle parent {}: {e}", parent.display()))?;
    let final_bundle = canon_parent.join(file_name);
    let _ = validate_bundle_output_path(&final_bundle, &args.cas_dir, &forbidden_refs)?;

    let (_staged_guard, staged_bundle) = create_private_bundle_stage_dir(&canon_parent)?;

    let adapter = GitBorderAdapter::new();
    let mut report =
        verify_bundle_snapshot_roundtrip(&store, &ledger, &adapter, &project, &staged_bundle)
            .map_err(|e| format!("verify-bundle roundtrip failed: {e}"))?;
    let staged_meta = fs::symlink_metadata(&staged_bundle)
        .map_err(|e| format!("stat staged bundle {}: {e}", staged_bundle.display()))?;
    if !staged_meta.is_file() || staged_meta.file_type().is_symlink() {
        return Err(format!(
            "staged bundle path is not a regular file: {}",
            staged_bundle.display()
        ));
    }
    publish_bundle_create_new(&staged_bundle, &final_bundle)?;
    report.bundle_path = final_bundle;
    Ok(build_verify_bundle_cli_report(&args.cas_dir, report))
}

fn run_verify_bundle(args: &VerifyBundleArgs) -> Result<i32, String> {
    let pg = Arc::new(open_store()?);
    let report = execute_verify_bundle(args, &pg)?;
    if args.json {
        print_json(&report)?;
    } else {
        println!(
            "spawn storage verify-bundle: PASS project={} bundle={} bytes={} snapshots_verified={} refs_verified={} local_only_large_files={} missing_local_only_large_files={}",
            report.project,
            report.bundle_path,
            report.bundle_bytes,
            report.snapshots_verified,
            report.refs_verified_count,
            report.local_only_large_files.len(),
            report.missing_local_only_large_files.len()
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn storage_subcommands_parse_pure_d6_and_refuse_retired_cutover() {
        let dir = std::env::temp_dir().join(format!("spawn-d6-ops-parse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cas = dir.join("cas");
        fs::create_dir_all(&cas).expect("mkdir cas");
        let cas_s = cas.to_string_lossy().into_owned();

        let err = parse_storage_command(&["cutover".to_string()]).expect_err("reject cutover");
        assert!(err.contains("unknown storage subcommand"), "{err}");

        let rec = parse_storage_command(&[
            "reconcile".to_string(),
            "--cas-dir".to_string(),
            cas_s.clone(),
            "--reason".to_string(),
            "restore".to_string(),
            "--json".to_string(),
        ])
        .expect("parse reconcile");
        assert!(matches!(
            rec,
            StorageCommand::Reconcile(ReconcileArgs {
                ref reason_prefix,
                json: true,
                ..
            }) if reason_prefix == "restore"
        ));

        let gc_zero = parse_storage_command(&[
            "gc".to_string(),
            "--cas-dir".to_string(),
            cas_s.clone(),
            "--grace-secs".to_string(),
            "0".to_string(),
        ])
        .expect_err("reject grace-secs 0");
        assert!(gc_zero.contains("at least 1"), "{gc_zero}");

        let bundle_in_cas = cas.join("out.bundle").to_string_lossy().into_owned();
        let in_cas_err = parse_storage_command(&[
            "verify-bundle".to_string(),
            "--cas-dir".to_string(),
            cas_s,
            "--bundle".to_string(),
            bundle_in_cas,
            "--project".to_string(),
            "p1".to_string(),
        ])
        .expect_err("refuse bundle inside cas dir");
        assert!(in_cas_err.contains("inside CAS directory"), "{in_cas_err}");

        #[cfg(unix)]
        {
            let real_dir = dir.join("real");
            fs::create_dir_all(&real_dir).expect("mkdir real");
            let sym_cas = dir.join("sym-cas");
            symlink(&real_dir, &sym_cas).expect("symlink cas");
            let sym_err = parse_storage_command(&[
                "reconcile".to_string(),
                "--cas-dir".to_string(),
                sym_cas.to_string_lossy().into_owned(),
            ])
            .expect_err("refuse symlink cas");
            assert!(sym_err.contains("must not be a symlink"), "{sym_err}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_store_gc_fence_bound_binds_fresh_cas_and_fails_closed_on_wrong_db() {
        let dir = std::env::temp_dir().join(format!(
            "spawn-d6-ops-fence-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let cas_dir = dir.join("cas");
        let cas = CasMerkleStore::open(&cas_dir).expect("open cas");

        let schema_a = spawn_postgres::testing::TestSchema::new("d6_ops_fence_a");
        let pg_a = schema_a.store();
        let status = ensure_store_gc_fence_bound(&cas, &pg_a).expect("bind fresh root");
        assert_eq!(status.binding.schema_name, schema_a.name());
        // Calling a second time on the same schema is idempotent.
        ensure_store_gc_fence_bound(&cas, &pg_a).expect("idempotent recheck");

        let schema_b = spawn_postgres::testing::TestSchema::new("d6_ops_fence_b");
        let pg_b = schema_b.store();
        let err = ensure_store_gc_fence_bound(&cas, &pg_b).expect_err("wrong schema must fail");
        assert!(
            err.contains("GC fence") || err.contains("mismatch"),
            "{err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn walk_bundle_allows_exempted_system_symlink_parent_and_rejects_non_dir_or_user_symlink() {
        let base_tmp = fs::canonicalize(std::env::temp_dir()).expect("canonicalize temp_dir");
        let dir = base_tmp.join(format!(
            "spawn-d6-ops-syslink-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let real_root = dir.join("private_tmp");
        let sub_dir = real_root.join("sub");
        fs::create_dir_all(&sub_dir).expect("mkdir sub_dir");
        let sys_link_dir = dir.join("fake_tmp");
        symlink(&real_root, &sys_link_dir).expect("symlink fake_tmp");

        let ok_bundle = sys_link_dir.join("sub/out.bundle");
        let walked = walk_bundle_components_no_symlink_with(&ok_bundle, |p| p == sys_link_dir)
            .expect("exempted system symlink-to-dir parent must succeed");
        assert_eq!(walked, ok_bundle);

        // User/unexempted symlinks still fail closed even when pointing to a directory.
        let user_err = walk_bundle_components_no_symlink_with(&ok_bundle, |_| false)
            .expect_err("unexempted symlink parent must fail closed");
        assert!(
            user_err.contains("must not traverse or point to a symlink"),
            "{user_err}"
        );

        // An exempted symlink pointing to a regular file still fails closed when used as a parent.
        let plain_file = dir.join("plain_file");
        fs::write(&plain_file, b"not a dir").expect("write plain_file");
        let sys_link_file = dir.join("fake_file_tmp");
        symlink(&plain_file, &sys_link_file).expect("symlink fake_file_tmp");
        let bad_bundle = sys_link_file.join("out.bundle");
        let not_dir_err =
            walk_bundle_components_no_symlink_with(&bad_bundle, |p| p == sys_link_file)
                .expect_err("exempted symlink to non-directory parent must fail closed");
        assert!(
            not_dir_err.contains("bundle parent is not a directory"),
            "{not_dir_err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
