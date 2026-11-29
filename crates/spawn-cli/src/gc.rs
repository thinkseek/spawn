//! Host disk, immutable release, and PostgreSQL systemic auto-GC (`spawn gc`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::Value;
use spawn_postgres::gc::MAX_MAX_ROW_DELETES;
use spawn_postgres::{ActiveRemoteJobRefs, GcPolicy, GcSweepOutcome};

use crate::config::{Flags, env_value, open_store};

/// Usage text printed by `spawn gc --help` (`main`'s help table reads this).
pub(crate) const USAGE: &str = "\
usage: spawn gc [--apply] [--json] [--db-only | --disk-only] [--rsi-dir <dir>] [--keep-releases <N>] [--queue-retention-days <N>] [--jobs-retention-days <N>] [--artifact-retention-days <N>]
       (systemic auto-GC for stale shards, expired queue leases, bounded DB tables, immutable releases & node artifacts; dry-run by default)";

const DEFAULT_KEEP_RELEASES: usize = 3;
const MIN_KEEP_RELEASES: usize = 2;

const DEFAULT_QUEUE_RETENTION_DAYS: u64 = 14;
const MIN_QUEUE_RETENTION_DAYS: u64 = 1;
const MAX_QUEUE_RETENTION_DAYS: u64 = 365;

const DEFAULT_JOBS_RETENTION_DAYS: u64 = 30;
const MIN_JOBS_RETENTION_DAYS: u64 = 1;
const MAX_JOBS_RETENTION_DAYS: u64 = 365;

const DEFAULT_ARTIFACT_RETENTION_DAYS: u64 = 7;
const MIN_ARTIFACT_RETENTION_DAYS: u64 = 1;
const MAX_ARTIFACT_RETENTION_DAYS: u64 = 3_650;

const PRE_UPGRADE_RETENTION_SECS: u64 = 14 * 86_400;
const LEGACY_WEB_RETENTION_SECS: u64 = 7 * 86_400;
const GC_TRASH_PREFIX: &str = ".gc-trash-";
const GC_TRASH_STALE_SECS: u64 = 3_600;
const MS_PER_DAY: i64 = 86_400_000;

static TRASH_SEQ: AtomicU64 = AtomicU64::new(1);

const SWITCHES: &[&str] = &["apply", "json", "db-only", "disk-only"];
const ALLOWED_VALUE_FLAGS: &[&str] = &[
    "rsi-dir",
    "keep-releases",
    "queue-retention-days",
    "jobs-retention-days",
    "artifact-retention-days",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GcScope {
    All,
    DbOnly,
    DiskOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GcOptions {
    apply: bool,
    json: bool,
    scope: GcScope,
    rsi_dir: PathBuf,
    keep_releases: usize,
    queue_retention_days: u64,
    jobs_retention_days: u64,
    artifact_retention_days: u64,
}

impl GcOptions {
    fn db_policy(&self) -> GcPolicy {
        GcPolicy {
            apply: self.apply,
            queue_retention_ms: i64::try_from(self.queue_retention_days)
                .unwrap_or(i64::MAX)
                .saturating_mul(MS_PER_DAY),
            jobs_retention_ms: i64::try_from(self.jobs_retention_days)
                .unwrap_or(i64::MAX)
                .saturating_mul(MS_PER_DAY),
            max_row_deletes: MAX_MAX_ROW_DELETES.min(10_000),
        }
    }
}

/// Host release, `web-extracted/`, and legacy `web.prev`/`web.pre-symlink` GC summary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReleaseGcOutcome {
    pub(crate) skipped_reason: Option<String>,
    pub(crate) retained_tags: Vec<String>,
    pub(crate) pruned_releases: Vec<String>,
    pub(crate) pruned_web_extracted: Vec<String>,
    pub(crate) pruned_legacy_web: Vec<String>,
    pub(crate) freed_bytes: u64,
}

/// Host `node-artifacts/` and `node-results/` orphan GC summary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ArtifactGcOutcome {
    pub(crate) skipped_reason: Option<String>,
    pub(crate) pruned_results: Vec<String>,
    pub(crate) pruned_artifacts: Vec<String>,
    pub(crate) pruned_cache_entries: usize,
    pub(crate) pruned_tmp_entries: usize,
    pub(crate) freed_bytes: u64,
}

/// Combined systemic auto-GC report emitted by `spawn gc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GcReport {
    pub(crate) dry_run: bool,
    pub(crate) db: Option<GcSweepOutcome>,
    pub(crate) releases: ReleaseGcOutcome,
    pub(crate) artifacts: ArtifactGcOutcome,
    pub(crate) warnings: Vec<String>,
}

/// Entrypoint for `spawn gc`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let options = parse_args(rest)?;
    let now = SystemTime::now();
    let mut warnings = Vec::new();

    let (db_outcome, active_refs, artifact_skip_fallback) = match options.scope {
        GcScope::DiskOnly => (None, None, Some("disk_only_mode".to_string())),
        GcScope::All | GcScope::DbOnly => {
            let store = open_store()?;
            let policy = options.db_policy();
            let sweep = store
                .gc_sweep(&policy)
                .map_err(|err| format!("spawn_gc_sweep failed: {err}"))?;
            if options.scope == GcScope::DbOnly {
                (Some(sweep), None, Some("db_only_mode".to_string()))
            } else {
                match store.active_remote_job_refs() {
                    Ok(refs) => (Some(sweep), Some(refs), None),
                    Err(err) => {
                        warnings.push(format!(
                            "failed to query active remote jobs; skipping artifact GC fail-closed: {err}"
                        ));
                        (Some(sweep), None, Some("db_unavailable".to_string()))
                    }
                }
            }
        }
    };

    let releases = if options.scope == GcScope::DbOnly {
        ReleaseGcOutcome {
            skipped_reason: Some("db_only_mode".to_string()),
            ..ReleaseGcOutcome::default()
        }
    } else {
        sweep_releases(
            &options.rsi_dir,
            options.keep_releases,
            options.apply,
            now,
            &mut warnings,
        )?
    };

    let artifacts = if let Some(skip_reason) = artifact_skip_fallback {
        ArtifactGcOutcome {
            skipped_reason: Some(skip_reason),
            ..ArtifactGcOutcome::default()
        }
    } else {
        let artifacts_dir = resolve_optional_dir("SPAWN_NODE_ARTIFACTS")?
            .unwrap_or_else(|| options.rsi_dir.join("node-artifacts"));
        let results_dir = resolve_optional_dir("SPAWN_NODE_RESULTS")?
            .unwrap_or_else(|| options.rsi_dir.join("node-results"));
        sweep_artifacts(
            &artifacts_dir,
            &results_dir,
            options.artifact_retention_days,
            options.apply,
            active_refs.as_ref(),
            now,
            &mut warnings,
        )?
    };

    let report = GcReport {
        dry_run: !options.apply,
        db: db_outcome,
        releases,
        artifacts,
        warnings,
    };

    if options.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| format!("serialize gc report: {err}"))?;
        println!("{json}");
    } else {
        print_human_report(&report);
    }
    Ok(0)
}

fn resolve_optional_dir(env_name: &str) -> Result<Option<PathBuf>, String> {
    let Some(raw) = env_value(env_name) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!("{env_name} must be an absolute path: {trimmed}"));
    }
    Ok(Some(path))
}

fn parse_u64_in_range(
    flags: &Flags,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    let Some(raw) = flags.get(name) else {
        return Ok(default);
    };
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("--{name} must be a whole integer ({min}..={max}), got {raw:?}"))?;
    if parsed < min || parsed > max {
        return Err(format!("--{name} {parsed} out of range ({min}..={max})"));
    }
    Ok(parsed)
}

fn parse_args(rest: &[String]) -> Result<GcOptions, String> {
    let flags = Flags::parse_with_switches(rest, SWITCHES)?;
    for name in flags.names() {
        if !ALLOWED_VALUE_FLAGS.contains(&name) {
            return Err(format!("unknown flag --{name}"));
        }
    }
    let db_only = flags.switch("db-only");
    let disk_only = flags.switch("disk-only");
    if db_only && disk_only {
        return Err("--db-only and --disk-only cannot be used together".to_string());
    }
    let scope = if db_only {
        GcScope::DbOnly
    } else if disk_only {
        GcScope::DiskOnly
    } else {
        GcScope::All
    };

    let rsi_dir = match flags.get("rsi-dir") {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("--rsi-dir must not be empty".to_string());
            }
            PathBuf::from(trimmed)
        }
        None => resolve_default_rsi_dir()?,
    };
    if !rsi_dir.is_absolute() {
        return Err(format!(
            "--rsi-dir must be an absolute path: {}",
            rsi_dir.display()
        ));
    }

    let keep_releases_u64 = parse_u64_in_range(
        &flags,
        "keep-releases",
        DEFAULT_KEEP_RELEASES as u64,
        MIN_KEEP_RELEASES as u64,
        1_000,
    )?;
    let keep_releases = usize::try_from(keep_releases_u64)
        .map_err(|_| "--keep-releases exceeds platform usize".to_string())?;

    let queue_retention_days = parse_u64_in_range(
        &flags,
        "queue-retention-days",
        DEFAULT_QUEUE_RETENTION_DAYS,
        MIN_QUEUE_RETENTION_DAYS,
        MAX_QUEUE_RETENTION_DAYS,
    )?;
    let jobs_retention_days = parse_u64_in_range(
        &flags,
        "jobs-retention-days",
        DEFAULT_JOBS_RETENTION_DAYS,
        MIN_JOBS_RETENTION_DAYS,
        MAX_JOBS_RETENTION_DAYS,
    )?;
    let artifact_retention_days = parse_u64_in_range(
        &flags,
        "artifact-retention-days",
        DEFAULT_ARTIFACT_RETENTION_DAYS,
        MIN_ARTIFACT_RETENTION_DAYS,
        MAX_ARTIFACT_RETENTION_DAYS,
    )?;

    Ok(GcOptions {
        apply: flags.switch("apply"),
        json: flags.switch("json"),
        scope,
        rsi_dir,
        keep_releases,
        queue_retention_days,
        jobs_retention_days,
        artifact_retention_days,
    })
}

fn resolve_default_rsi_dir() -> Result<PathBuf, String> {
    if let Some(dir) = resolve_optional_dir("SPAWN_RSI_DIR")? {
        return Ok(dir);
    }
    let home = env_value("HOME")
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "HOME or --rsi-dir is required for host disk GC".to_string())?;
    let home_path = PathBuf::from(&home);
    if !home_path.is_absolute() {
        return Err(format!("HOME must be an absolute path: {home}"));
    }
    Ok(home_path.join(".local/share/spawn-rsi"))
}

fn is_single_normal_name(name: &OsStr) -> Option<String> {
    let mut comps = Path::new(name).components();
    let Some(Component::Normal(norm)) = comps.next() else {
        return None;
    };
    if comps.next().is_some() {
        return None;
    }
    norm.to_str().map(str::to_string)
}

fn canonical_real_dir(
    canonical_root: &Path,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<PathBuf>, String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", dir.display())),
    };
    if meta.file_type().is_symlink() {
        warnings.push(format!("refusing symlink directory {}", dir.display()));
        return Ok(None);
    }
    if !meta.is_dir() {
        warnings.push(format!(
            "expected directory, found non-directory {}",
            dir.display()
        ));
        return Ok(None);
    }
    let canon =
        fs::canonicalize(dir).map_err(|err| format!("canonicalize {}: {err}", dir.display()))?;
    if !canon.starts_with(canonical_root) {
        return Err(format!(
            "directory {} resolves outside {}",
            dir.display(),
            canonical_root.display()
        ));
    }
    Ok(Some(canon))
}

fn verified_child_path(
    parent_canon: &Path,
    parent_dir: &Path,
    name: &OsStr,
) -> Result<Option<(String, PathBuf, fs::Metadata)>, String> {
    let Some(label) = is_single_normal_name(name) else {
        return Ok(None);
    };
    let child = parent_dir.join(&label);
    let actual_parent = fs::canonicalize(parent_dir)
        .map_err(|err| format!("canonicalize {}: {err}", parent_dir.display()))?;
    if actual_parent != parent_canon {
        return Err(format!(
            "parent directory changed unexpectedly: {}",
            parent_dir.display()
        ));
    }
    let meta = match fs::symlink_metadata(&child) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", child.display())),
    };
    Ok(Some((label, child, meta)))
}

fn tree_bytes_no_follow(path: &Path, meta: &fs::Metadata) -> u64 {
    if meta.file_type().is_symlink() {
        return 0;
    }
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0_u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p) {
            total = total.saturating_add(tree_bytes_no_follow(&p, &m));
        }
    }
    total
}

fn max_dir_mtime_no_follow(path: &Path, meta: &fs::Metadata) -> SystemTime {
    let mut newest = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return newest;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return newest;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p)
            && let Ok(mod_t) = m.modified()
            && mod_t > newest
        {
            newest = mod_t;
        }
    }
    newest
}

enum TryLockOutcome {
    Busy,
    Error(String),
}

fn try_lock_self_upgrade(rsi_dir: &Path, apply: bool) -> Result<Option<File>, TryLockOutcome> {
    let lock_path = rsi_dir.join("self-upgrade.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(TryLockOutcome::Error(format!(
                "refusing symlink lock file {}",
                lock_path.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !apply => {
            return Ok(None);
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(TryLockOutcome::Error(format!(
                "stat {}: {err}",
                lock_path.display()
            )));
        }
        _ => {}
    }

    let file = if apply {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
    } else {
        OpenOptions::new().read(true).write(true).open(&lock_path)
    }
    .map_err(|err| TryLockOutcome::Error(format!("open {}: {err}", lock_path.display())))?;

    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Err(TryLockOutcome::Busy),
        Err(TryLockError::Error(err)) => Err(TryLockOutcome::Error(format!(
            "flock {}: {err}",
            lock_path.display()
        ))),
    }
}

fn extract_tag_after_segment(path: &Path, segment: &str) -> Option<String> {
    let comps: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str().map(str::to_string),
            _ => None,
        })
        .collect();
    for (idx, comp) in comps.iter().enumerate() {
        if comp == segment
            && let Some(tag) = comps.get(idx + 1)
            && !tag.is_empty()
            && !tag.starts_with('.')
        {
            return Some(tag.clone());
        }
    }
    None
}

fn collect_symlink_release_tags(
    rsi_dir: &Path,
    canonical_rsi: &Path,
    retained: &mut BTreeSet<String>,
) {
    for link_name in ["current", "previous", "web"] {
        let link_path = rsi_dir.join(link_name);
        let Ok(meta) = fs::symlink_metadata(&link_path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        if let Ok(raw_target) = fs::read_link(&link_path) {
            if let Some(tag) = extract_tag_after_segment(&raw_target, "releases") {
                retained.insert(tag);
            }
            if let Some(tag) = extract_tag_after_segment(&raw_target, "web-extracted") {
                retained.insert(tag);
            }
        }
        if let Ok(canon_target) = fs::canonicalize(&link_path)
            && canon_target.starts_with(canonical_rsi)
        {
            if let Some(tag) = extract_tag_after_segment(&canon_target, "releases") {
                retained.insert(tag);
            }
            if let Some(tag) = extract_tag_after_segment(&canon_target, "web-extracted") {
                retained.insert(tag);
            }
        }
    }
}

fn read_upgrade_state_tags(
    rsi_dir: &Path,
    retained: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let state_path = rsi_dir.join("upgrade-state.json");
    let meta = match fs::symlink_metadata(&state_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(format!("stat {}: {err}", state_path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 1_048_576 {
        return Ok(false);
    }
    let Ok(raw) = fs::read_to_string(&state_path) else {
        return Ok(false);
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(false);
    };
    for key in ["current_version", "previous_version", "target_version"] {
        if let Some(Value::String(tag)) = map.get(key) {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                retained.insert(trimmed.to_string());
            }
        }
    }
    Ok(true)
}

fn is_valid_dir_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        && fs::metadata(path).is_ok_and(|m| m.is_dir())
}

fn age_exceeds(now: SystemTime, mtime: SystemTime, threshold: Duration) -> bool {
    now.duration_since(mtime).is_ok_and(|age| age > threshold)
}

fn age_within(now: SystemTime, mtime: SystemTime, threshold: Duration) -> bool {
    !age_exceeds(now, mtime, threshold)
}

struct StagedTrash {
    parent_canon: PathBuf,
    trash_path: PathBuf,
}

fn verify_non_symlink_under_parent(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", child.display()));
    }
    let Some(parent) = child.parent() else {
        return Err(format!("path without parent: {}", child.display()));
    };
    let canon_parent = fs::canonicalize(parent)
        .map_err(|err| format!("canonicalize {}: {err}", parent.display()))?;
    if canon_parent != parent_canon {
        return Err(format!("escaped parent boundary for {}", child.display()));
    }
    Ok(())
}

fn remove_verified_entry(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
    apply: bool,
) -> Result<u64, String> {
    verify_non_symlink_under_parent(parent_canon, child, meta)?;
    let bytes = tree_bytes_no_follow(child, meta);
    if apply {
        if meta.is_dir() {
            fs::remove_dir_all(child)
                .map_err(|err| format!("remove directory {}: {err}", child.display()))?;
        } else {
            fs::remove_file(child)
                .map_err(|err| format!("remove file {}: {err}", child.display()))?;
        }
    }
    Ok(bytes)
}

fn detach_verified_dir(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
    label: &str,
    apply: bool,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
) -> Result<(), String> {
    verify_non_symlink_under_parent(parent_canon, child, meta)?;
    if !meta.is_dir() {
        return Err(format!("expected directory {}", child.display()));
    }
    if !apply {
        dry_paths.push(child.to_path_buf());
        return Ok(());
    }
    let parent = child
        .parent()
        .ok_or_else(|| format!("path without parent: {}", child.display()))?;
    let seq = TRASH_SEQ.fetch_add(1, Ordering::Relaxed);
    let trash_name = format!("{GC_TRASH_PREFIX}{}-{seq}-{label}", std::process::id());
    let trash_path = parent.join(trash_name);
    fs::rename(child, &trash_path).map_err(|err| {
        format!(
            "rename {} -> {}: {err}",
            child.display(),
            trash_path.display()
        )
    })?;
    staged.push(StagedTrash {
        parent_canon: parent_canon.to_path_buf(),
        trash_path,
    });
    Ok(())
}

fn sweep_stale_trash_in_dir(
    parent_canon: &Path,
    parent_dir: &Path,
    now: SystemTime,
    apply: bool,
    freed_bytes: &mut u64,
) -> Result<(), String> {
    let entries = match fs::read_dir(parent_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("read_dir {}: {err}", parent_dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((name, path, meta)) =
            verified_child_path(parent_canon, parent_dir, &entry.file_name())?
        else {
            continue;
        };
        if !name.starts_with(GC_TRASH_PREFIX) || meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if age_exceeds(now, mtime, Duration::from_secs(GC_TRASH_STALE_SECS)) {
            let bytes = remove_verified_entry(parent_canon, &path, &meta, apply)?;
            *freed_bytes = freed_bytes.saturating_add(bytes);
        }
    }
    Ok(())
}

struct ReleaseSweepCtx<'a> {
    rsi_dir: &'a Path,
    canonical_rsi: &'a Path,
    keep_releases: usize,
    apply: bool,
    now: SystemTime,
}

fn prune_release_dirs(
    ctx: &ReleaseSweepCtx<'_>,
    retained: &mut BTreeSet<String>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let releases_dir = ctx.rsi_dir.join("releases");
    let Some(releases_canon) = canonical_real_dir(ctx.canonical_rsi, &releases_dir, warnings)?
    else {
        return Ok(());
    };
    let mut release_entries: Vec<(String, PathBuf, fs::Metadata, SystemTime)> = Vec::new();
    for entry in fs::read_dir(&releases_dir)
        .map_err(|err| format!("read_dir {}: {err}", releases_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((tag, path, meta)) =
            verified_child_path(&releases_canon, &releases_dir, &entry.file_name())?
        else {
            continue;
        };
        if tag.starts_with('.') {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            warnings.push(format!(
                "skipping non-dir/symlink release entry {}",
                path.display()
            ));
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        release_entries.push((tag, path, meta, mtime));
    }

    release_entries.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
    for (idx, (tag, _, _, mtime)) in release_entries.iter().enumerate() {
        if idx < ctx.keep_releases
            || (tag.starts_with("pre-upgrade-")
                && age_within(
                    ctx.now,
                    *mtime,
                    Duration::from_secs(PRE_UPGRADE_RETENTION_SECS),
                ))
        {
            retained.insert(tag.clone());
        }
    }

    for (tag, path, meta, _) in release_entries {
        if retained.contains(&tag) {
            continue;
        }
        detach_verified_dir(
            &releases_canon,
            &path,
            &meta,
            &tag,
            ctx.apply,
            dry_paths,
            staged,
        )?;
        out.pruned_releases.push(tag);
    }
    Ok(())
}

fn prune_web_extracted(
    ctx: &ReleaseSweepCtx<'_>,
    retained: &BTreeSet<String>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let web_dir = ctx.rsi_dir.join("web-extracted");
    let Some(web_canon) = canonical_real_dir(ctx.canonical_rsi, &web_dir, warnings)? else {
        return Ok(());
    };
    let mut candidates = Vec::new();
    for entry in
        fs::read_dir(&web_dir).map_err(|err| format!("read_dir {}: {err}", web_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((tag, path, meta)) =
            verified_child_path(&web_canon, &web_dir, &entry.file_name())?
        else {
            continue;
        };
        if tag.starts_with('.') {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            warnings.push(format!(
                "skipping non-dir/symlink web-extracted entry {}",
                path.display()
            ));
            continue;
        }
        if !retained.contains(&tag) {
            candidates.push((tag, path, meta));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    for (tag, path, meta) in candidates {
        detach_verified_dir(&web_canon, &path, &meta, &tag, ctx.apply, dry_paths, staged)?;
        out.pruned_web_extracted.push(tag);
    }
    Ok(())
}

fn prune_legacy_web(
    ctx: &ReleaseSweepCtx<'_>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
) -> Result<(), String> {
    if !is_valid_dir_symlink(&ctx.rsi_dir.join("web"))
        || !is_valid_dir_symlink(&ctx.rsi_dir.join("previous"))
    {
        return Ok(());
    }
    for legacy in ["web.prev", "web.pre-symlink"] {
        let Some((name, path, meta)) =
            verified_child_path(ctx.canonical_rsi, ctx.rsi_dir, OsStr::new(legacy))?
        else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if age_exceeds(
            ctx.now,
            mtime,
            Duration::from_secs(LEGACY_WEB_RETENTION_SECS),
        ) {
            detach_verified_dir(
                ctx.canonical_rsi,
                &path,
                &meta,
                &name,
                ctx.apply,
                dry_paths,
                staged,
            )?;
            out.pruned_legacy_web.push(name);
        }
    }
    Ok(())
}

fn sweep_releases(
    rsi_dir: &Path,
    keep_releases: usize,
    apply: bool,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<ReleaseGcOutcome, String> {
    let rsi_meta = match fs::symlink_metadata(rsi_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReleaseGcOutcome {
                skipped_reason: Some("rsi_dir_missing".to_string()),
                ..ReleaseGcOutcome::default()
            });
        }
        Err(err) => return Err(format!("stat {}: {err}", rsi_dir.display())),
    };
    if rsi_meta.file_type().is_symlink() || !rsi_meta.is_dir() {
        return Err(format!(
            "rsi_dir {} must be a real non-symlink directory",
            rsi_dir.display()
        ));
    }
    let canonical_rsi = fs::canonicalize(rsi_dir)
        .map_err(|err| format!("canonicalize {}: {err}", rsi_dir.display()))?;

    let lock_guard = match try_lock_self_upgrade(rsi_dir, apply) {
        Ok(guard) => guard,
        Err(TryLockOutcome::Busy) => {
            return Ok(ReleaseGcOutcome {
                skipped_reason: Some("upgrade_in_progress".to_string()),
                ..ReleaseGcOutcome::default()
            });
        }
        Err(TryLockOutcome::Error(err)) => return Err(err),
    };

    let mut retained = BTreeSet::new();
    collect_symlink_release_tags(rsi_dir, &canonical_rsi, &mut retained);
    if !read_upgrade_state_tags(rsi_dir, &mut retained)? {
        drop(lock_guard);
        warnings.push("corrupt or unreadable upgrade-state.json; skipping release GC".to_string());
        return Ok(ReleaseGcOutcome {
            skipped_reason: Some("corrupt_upgrade_state".to_string()),
            retained_tags: retained.into_iter().collect(),
            ..ReleaseGcOutcome::default()
        });
    }

    let ctx = ReleaseSweepCtx {
        rsi_dir,
        canonical_rsi: &canonical_rsi,
        keep_releases,
        apply,
        now,
    };
    let mut out = ReleaseGcOutcome::default();
    let mut dry_paths = Vec::new();
    let mut staged = Vec::new();
    prune_release_dirs(
        &ctx,
        &mut retained,
        &mut out,
        &mut dry_paths,
        &mut staged,
        warnings,
    )?;
    prune_web_extracted(
        &ctx,
        &retained,
        &mut out,
        &mut dry_paths,
        &mut staged,
        warnings,
    )?;
    prune_legacy_web(&ctx, &mut out, &mut dry_paths, &mut staged)?;

    // Release `self-upgrade.lock` immediately after metadata + O(1) atomic renames;
    // recursive `remove_dir_all` runs outside the upgrade lock below.
    drop(lock_guard);

    for item in staged {
        let meta = match fs::symlink_metadata(&item.trash_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("stat {}: {err}", item.trash_path.display())),
        };
        let bytes = remove_verified_entry(&item.parent_canon, &item.trash_path, &meta, true)?;
        out.freed_bytes = out.freed_bytes.saturating_add(bytes);
    }
    for path in dry_paths {
        if let Ok(meta) = fs::symlink_metadata(&path) {
            out.freed_bytes = out
                .freed_bytes
                .saturating_add(tree_bytes_no_follow(&path, &meta));
        }
    }

    // Reclaim stale leftover `.gc-trash-*` directories (>1h) from any interrupted run.
    sweep_stale_trash_roots(
        &canonical_rsi,
        rsi_dir,
        now,
        apply,
        &mut out.freed_bytes,
        warnings,
    )?;

    out.pruned_releases.sort();
    out.retained_tags = retained.into_iter().collect();
    Ok(out)
}

fn sweep_stale_trash_roots(
    canonical_rsi: &Path,
    rsi_dir: &Path,
    now: SystemTime,
    apply: bool,
    freed_bytes: &mut u64,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    if let Some(rel_canon) = canonical_real_dir(canonical_rsi, &rsi_dir.join("releases"), warnings)?
    {
        sweep_stale_trash_in_dir(
            &rel_canon,
            &rsi_dir.join("releases"),
            now,
            apply,
            freed_bytes,
        )?;
    }
    if let Some(web_canon) =
        canonical_real_dir(canonical_rsi, &rsi_dir.join("web-extracted"), warnings)?
    {
        sweep_stale_trash_in_dir(
            &web_canon,
            &rsi_dir.join("web-extracted"),
            now,
            apply,
            freed_bytes,
        )?;
    }
    sweep_stale_trash_in_dir(canonical_rsi, rsi_dir, now, apply, freed_bytes)?;
    Ok(())
}

fn job_id_of_result_entry(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((job_id, epoch))
            if !job_id.is_empty()
                && !epoch.is_empty()
                && epoch.bytes().all(|b| b.is_ascii_digit()) =>
        {
            job_id
        }
        _ => name,
    }
}

fn collect_digests_from_text(text: &str, out: &mut BTreeSet<String>) {
    for algo in ["sha256:", "blake3:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(algo) {
            let after = &rest[pos + algo.len()..];
            if after.len() >= 64 {
                let hex = &after[..64];
                if hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    out.insert(format!("{algo}{}", hex.to_ascii_lowercase()));
                }
            }
            rest = &rest[pos + algo.len()..];
        }
    }
}

fn protect_registry_manifest(
    artifacts_dir: &Path,
    protected: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let manifest_path = artifacts_dir.join("registry-manifest.json");
    let meta = match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(format!("stat {}: {err}", manifest_path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
        return Ok(false);
    }
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return Ok(false);
    };
    collect_digests_from_text(&raw, protected);
    Ok(true)
}

struct ArtifactSweepCtx<'a> {
    retention: Duration,
    apply: bool,
    refs: &'a ActiveRemoteJobRefs,
    now: SystemTime,
}

fn confirm_still_expired_before_delete(
    parent_canon: &Path,
    path: &Path,
    retention: Duration,
    dir_mode: bool,
) -> Result<Option<fs::Metadata>, String> {
    let Some(parent) = path.parent() else {
        return Err(format!("path without parent: {}", path.display()));
    };
    let actual_parent = fs::canonicalize(parent)
        .map_err(|err| format!("canonicalize {}: {err}", parent.display()))?;
    if actual_parent != parent_canon {
        return Err(format!("escaped parent boundary for {}", path.display()));
    }
    let fresh_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };
    if fresh_meta.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", path.display()));
    }
    let fresh_mtime = if dir_mode {
        max_dir_mtime_no_follow(path, &fresh_meta)
    } else {
        fresh_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)
    };
    if !age_exceeds(SystemTime::now(), fresh_mtime, retention) {
        return Ok(None);
    }
    Ok(Some(fresh_meta))
}

fn sweep_artifacts_cache_and_tmp(
    ctx: &ArtifactSweepCtx<'_>,
    artifacts_canon: &Path,
    artifacts_dir: &Path,
    protected: &mut BTreeSet<String>,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let cache_dir = artifacts_dir.join(".cache");
    if let Some(cache_canon) = canonical_real_dir(artifacts_canon, &cache_dir, warnings)? {
        for entry in fs::read_dir(&cache_dir)
            .map_err(|err| format!("read_dir {}: {err}", cache_dir.display()))?
        {
            let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
            let Some((_, path, meta)) =
                verified_child_path(&cache_canon, &cache_dir, &entry.file_name())?
            else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let mut entry_digests = BTreeSet::new();
            if let Ok(text) = fs::read_to_string(&path) {
                collect_digests_from_text(&text, &mut entry_digests);
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let active_hit = entry_digests
                .iter()
                .any(|d| ctx.refs.artifact_digests.contains(d));
            if active_hit || age_within(ctx.now, mtime, ctx.retention) {
                protected.extend(entry_digests);
                continue;
            }
            let delete_meta = if ctx.apply {
                let Some(fresh_meta) =
                    confirm_still_expired_before_delete(&cache_canon, &path, ctx.retention, false)?
                else {
                    protected.extend(entry_digests);
                    continue;
                };
                fresh_meta
            } else {
                meta
            };
            let bytes = remove_verified_entry(&cache_canon, &path, &delete_meta, ctx.apply)?;
            out.freed_bytes = out.freed_bytes.saturating_add(bytes);
            out.pruned_cache_entries += 1;
        }
    }

    let tmp_dir = artifacts_dir.join(".tmp");
    if let Some(tmp_canon) = canonical_real_dir(artifacts_canon, &tmp_dir, warnings)? {
        for entry in fs::read_dir(&tmp_dir)
            .map_err(|err| format!("read_dir {}: {err}", tmp_dir.display()))?
        {
            let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
            let Some((_, path, meta)) =
                verified_child_path(&tmp_canon, &tmp_dir, &entry.file_name())?
            else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let mtime = max_dir_mtime_no_follow(&path, &meta);
            if age_exceeds(ctx.now, mtime, ctx.retention) {
                let delete_meta = if ctx.apply {
                    let Some(fresh_meta) = confirm_still_expired_before_delete(
                        &tmp_canon,
                        &path,
                        ctx.retention,
                        true,
                    )?
                    else {
                        continue;
                    };
                    fresh_meta
                } else {
                    meta
                };
                let bytes = remove_verified_entry(&tmp_canon, &path, &delete_meta, ctx.apply)?;
                out.freed_bytes = out.freed_bytes.saturating_add(bytes);
                out.pruned_tmp_entries += 1;
            }
        }
    }
    Ok(())
}

fn prune_node_results(
    ctx: &ArtifactSweepCtx<'_>,
    results_dir: &Path,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let Ok(res_meta) = fs::symlink_metadata(results_dir) else {
        return Ok(());
    };
    if res_meta.file_type().is_symlink() || !res_meta.is_dir() {
        warnings.push(format!(
            "refusing non-dir/symlink results_dir {}",
            results_dir.display()
        ));
        return Ok(());
    }
    let res_canon = fs::canonicalize(results_dir)
        .map_err(|err| format!("canonicalize {}: {err}", results_dir.display()))?;
    for entry in fs::read_dir(results_dir)
        .map_err(|err| format!("read_dir {}: {err}", results_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((name, path, meta)) =
            verified_child_path(&res_canon, results_dir, &entry.file_name())?
        else {
            continue;
        };
        if name.starts_with('.') || meta.file_type().is_symlink() {
            continue;
        }
        let job_id = job_id_of_result_entry(&name);
        if ctx.refs.job_ids.contains(job_id) {
            continue;
        }
        let mtime = max_dir_mtime_no_follow(&path, &meta);
        if age_exceeds(ctx.now, mtime, ctx.retention) {
            let bytes = remove_verified_entry(&res_canon, &path, &meta, ctx.apply)?;
            out.freed_bytes = out.freed_bytes.saturating_add(bytes);
            out.pruned_results.push(name);
        }
    }
    Ok(())
}

fn prune_artifact_blobs(
    ctx: &ArtifactSweepCtx<'_>,
    art_canon: &Path,
    artifacts_dir: &Path,
    protected: &BTreeSet<String>,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    for algo in ["sha256", "blake3"] {
        let algo_dir = artifacts_dir.join(algo);
        let Some(algo_canon) = canonical_real_dir(art_canon, &algo_dir, warnings)? else {
            continue;
        };
        for shard_entry in fs::read_dir(&algo_dir)
            .map_err(|err| format!("read_dir {}: {err}", algo_dir.display()))?
        {
            let shard_entry = shard_entry.map_err(|err| format!("read_dir entry: {err}"))?;
            let Some((shard_name, shard_path, shard_meta)) =
                verified_child_path(&algo_canon, &algo_dir, &shard_entry.file_name())?
            else {
                continue;
            };
            if shard_meta.file_type().is_symlink() || !shard_meta.is_dir() {
                continue;
            }
            let shard_canon = fs::canonicalize(&shard_path)
                .map_err(|err| format!("canonicalize {}: {err}", shard_path.display()))?;
            for blob_entry in fs::read_dir(&shard_path)
                .map_err(|err| format!("read_dir {}: {err}", shard_path.display()))?
            {
                let blob_entry = blob_entry.map_err(|err| format!("read_dir entry: {err}"))?;
                let Some((hex, blob_path, blob_meta)) =
                    verified_child_path(&shard_canon, &shard_path, &blob_entry.file_name())?
                else {
                    continue;
                };
                if blob_meta.file_type().is_symlink() || !blob_meta.is_file() {
                    continue;
                }
                let digest = format!("{algo}:{}", hex.to_ascii_lowercase());
                if protected.contains(&digest) {
                    continue;
                }
                let mtime = blob_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if age_exceeds(ctx.now, mtime, ctx.retention) {
                    let delete_meta = if ctx.apply {
                        let Some(fresh_meta) = confirm_still_expired_before_delete(
                            &shard_canon,
                            &blob_path,
                            ctx.retention,
                            false,
                        )?
                        else {
                            continue;
                        };
                        fresh_meta
                    } else {
                        blob_meta
                    };
                    let bytes =
                        remove_verified_entry(&shard_canon, &blob_path, &delete_meta, ctx.apply)?;
                    out.freed_bytes = out.freed_bytes.saturating_add(bytes);
                    out.pruned_artifacts
                        .push(format!("{algo}/{shard_name}/{hex}"));
                }
            }
            if ctx.apply && fs::read_dir(&shard_path).is_ok_and(|mut it| it.next().is_none()) {
                let _ = fs::remove_dir(&shard_path);
            }
        }
    }
    Ok(())
}

fn prune_node_artifacts(
    ctx: &ArtifactSweepCtx<'_>,
    artifacts_dir: &Path,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let Ok(art_meta) = fs::symlink_metadata(artifacts_dir) else {
        return Ok(());
    };
    if art_meta.file_type().is_symlink() || !art_meta.is_dir() {
        warnings.push(format!(
            "refusing non-dir/symlink artifacts_dir {}",
            artifacts_dir.display()
        ));
        return Ok(());
    }
    let art_canon = fs::canonicalize(artifacts_dir)
        .map_err(|err| format!("canonicalize {}: {err}", artifacts_dir.display()))?;
    let mut protected = ctx.refs.artifact_digests.clone();
    if !protect_registry_manifest(artifacts_dir, &mut protected)? {
        warnings.push("unreadable registry-manifest.json; skipping node-artifacts GC".to_string());
        out.skipped_reason = Some("corrupt_registry_manifest".to_string());
        return Ok(());
    }

    sweep_artifacts_cache_and_tmp(
        ctx,
        &art_canon,
        artifacts_dir,
        &mut protected,
        out,
        warnings,
    )?;
    prune_artifact_blobs(ctx, &art_canon, artifacts_dir, &protected, out, warnings)?;

    // Also clean any non-CAS job-keyed top-level entries under node-artifacts/ outside reserved names.
    for entry in fs::read_dir(artifacts_dir)
        .map_err(|err| format!("read_dir {}: {err}", artifacts_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((name, path, meta)) =
            verified_child_path(&art_canon, artifacts_dir, &entry.file_name())?
        else {
            continue;
        };
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                "registry-manifest.json" | "sha256" | "blake3"
            )
            || meta.file_type().is_symlink()
        {
            continue;
        }
        let job_id = job_id_of_result_entry(&name);
        if ctx.refs.job_ids.contains(job_id) {
            continue;
        }
        let mtime = max_dir_mtime_no_follow(&path, &meta);
        if age_exceeds(ctx.now, mtime, ctx.retention) {
            let bytes = remove_verified_entry(&art_canon, &path, &meta, ctx.apply)?;
            out.freed_bytes = out.freed_bytes.saturating_add(bytes);
            out.pruned_artifacts.push(name);
        }
    }
    Ok(())
}

fn sweep_artifacts(
    artifacts_dir: &Path,
    results_dir: &Path,
    artifact_retention_days: u64,
    apply: bool,
    active_refs: Option<&ActiveRemoteJobRefs>,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<ArtifactGcOutcome, String> {
    let Some(refs) = active_refs else {
        return Ok(ArtifactGcOutcome {
            skipped_reason: Some("db_unavailable".to_string()),
            ..ArtifactGcOutcome::default()
        });
    };
    let ctx = ArtifactSweepCtx {
        retention: Duration::from_secs(artifact_retention_days.saturating_mul(86_400)),
        apply,
        refs,
        now,
    };
    let mut out = ArtifactGcOutcome::default();
    prune_node_results(&ctx, results_dir, &mut out, warnings)?;
    prune_node_artifacts(&ctx, artifacts_dir, &mut out, warnings)?;
    out.pruned_results.sort();
    out.pruned_artifacts.sort();
    Ok(out)
}

fn print_human_report(report: &GcReport) {
    println!(
        "spawn gc ({})",
        if report.dry_run { "dry-run" } else { "applied" }
    );
    if let Some(db) = &report.db {
        println!(
            "  db: active_bridges={} stale_shards={} expired_queue_leases={} deleted_queue_rows={} deleted_remote_jobs={} audit_event_id={}",
            db.active_bridges,
            db.stale_shards,
            db.expired_queue_leases,
            db.deleted_queue_rows,
            db.deleted_remote_jobs,
            db.audit_event_id
                .map_or_else(|| "none".to_string(), |id| id.to_string()),
        );
    }
    println!(
        "  releases: retained={} pruned_releases={} pruned_web_extracted={} pruned_legacy_web={} freed_bytes={} skipped={}",
        report.releases.retained_tags.len(),
        report.releases.pruned_releases.len(),
        report.releases.pruned_web_extracted.len(),
        report.releases.pruned_legacy_web.len(),
        report.releases.freed_bytes,
        report.releases.skipped_reason.as_deref().unwrap_or("none"),
    );
    println!(
        "  artifacts: pruned_results={} pruned_artifacts={} pruned_cache={} pruned_tmp={} freed_bytes={} skipped={}",
        report.artifacts.pruned_results.len(),
        report.artifacts.pruned_artifacts.len(),
        report.artifacts.pruned_cache_entries,
        report.artifacts.pruned_tmp_entries,
        report.artifacts.freed_bytes,
        report.artifacts.skipped_reason.as_deref().unwrap_or("none"),
    );
    for w in &report.warnings {
        eprintln!("spawn gc warning: {w}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "spawn_gc_test_{}_{}_{}",
                label,
                std::process::id(),
                unique
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set_old_mtime(path: &Path, age_secs: u64) {
        let target = SystemTime::now() - Duration::from_secs(age_secs);
        let file = OpenOptions::new()
            .read(true)
            .open(path)
            .expect("open for mtime");
        file.set_modified(target).expect("set_modified");
    }

    fn write_file(path: &Path, body: &[u8], age_secs: Option<u64>) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, body).expect("write file");
        if let Some(age) = age_secs {
            set_old_mtime(path, age);
        }
    }

    fn create_release(rsi: &Path, tag: &str, with_web_extracted: bool, age_secs: Option<u64>) {
        let rel = rsi.join("releases").join(tag);
        write_file(&rel.join("spawn"), b"bin", age_secs);
        if with_web_extracted {
            let web_ex = rsi.join("web-extracted").join(tag);
            write_file(&web_ex.join("index.html"), b"<html/>", age_secs);
            if let Some(age) = age_secs {
                set_old_mtime(&web_ex, age);
            }
        }
        if let Some(age) = age_secs {
            set_old_mtime(&rel, age);
        }
    }

    #[test]
    fn cli_flag_parsing_validates_bounds_and_conflicts() {
        let ok = parse_args(&[
            "--apply".into(),
            "--json".into(),
            "--rsi-dir".into(),
            "/tmp/rsi-gc".into(),
            "--keep-releases".into(),
            "2".into(),
            "--queue-retention-days".into(),
            "1".into(),
            "--jobs-retention-days".into(),
            "1".into(),
            "--artifact-retention-days".into(),
            "1".into(),
        ])
        .expect("valid flags");
        assert!(ok.apply);
        assert!(ok.json);
        assert_eq!(ok.keep_releases, 2);

        assert!(parse_args(&["--db-only".into(), "--disk-only".into()]).is_err());
        assert!(
            parse_args(&[
                "--keep-releases".into(),
                "1".into(),
                "--rsi-dir".into(),
                "/tmp/x".into(),
            ])
            .is_err()
        );
        assert!(
            parse_args(&[
                "--stale-exec-secs".into(),
                "300".into(),
                "--rsi-dir".into(),
                "/tmp/x".into(),
            ])
            .is_err(),
            "retired --stale-exec-secs flag must be rejected"
        );
        assert!(
            parse_args(&[
                "--artifact-retention-days".into(),
                "0".into(),
                "--rsi-dir".into(),
                "/tmp/x".into(),
            ])
            .is_err()
        );
        assert!(parse_args(&["--rsi-dir".into(), "relative/path".into()]).is_err());
    }

    #[test]
    fn release_gc_skips_when_upgrade_lock_is_held() {
        let tmp = TempDir::new("lock_busy");
        create_release(&tmp.0, "v1", true, Some(40 * 86_400));
        create_release(&tmp.0, "v2", true, Some(30 * 86_400));
        create_release(&tmp.0, "v3", true, Some(20 * 86_400));

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(tmp.0.join("self-upgrade.lock"))
            .expect("open lock");
        lock_file.lock().expect("hold exclusive lock");

        let mut warnings = Vec::new();
        let res = sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings)
            .expect("sweep releases");
        assert_eq!(res.skipped_reason.as_deref(), Some("upgrade_in_progress"));
        assert!(tmp.0.join("releases/v1").exists());
    }

    #[test]
    fn release_gc_protects_retained_set_legacy_web_and_symlinks() {
        let tmp = TempDir::new("retention_matrix");
        let outside = TempDir::new("outside_target");
        write_file(&outside.0.join("precious.txt"), b"keep", None);

        create_release(&tmp.0, "v1-old", true, Some(40 * 86_400));
        create_release(&tmp.0, "v2-prev", true, Some(35 * 86_400));
        create_release(&tmp.0, "v3-target", true, Some(30 * 86_400));
        create_release(&tmp.0, "v4-recent", true, Some(2 * 86_400));
        create_release(&tmp.0, "v5-curr", true, Some(86_400));
        create_release(&tmp.0, "pre-upgrade-recent", false, Some(3 * 86_400));
        create_release(&tmp.0, "pre-upgrade-stale", false, Some(20 * 86_400));

        symlink("releases/v5-curr", tmp.0.join("current")).expect("current link");
        symlink("releases/v2-prev", tmp.0.join("previous")).expect("previous link");
        symlink("web-extracted/v5-curr", tmp.0.join("web")).expect("web link");
        write_file(
            &tmp.0.join("upgrade-state.json"),
            br#"{"current_version":"v5-curr","previous_version":"v2-prev","target_version":"v3-target"}"#,
            None,
        );

        // Symlink escape trap inside releases/: must never touch outside target.
        symlink(&outside.0, tmp.0.join("releases/escape-link")).expect("escape symlink");

        // Legacy web.prev (8 days old) and web.pre-symlink (3 days old).
        write_file(&tmp.0.join("web.prev/app.js"), b"old", Some(8 * 86_400));
        set_old_mtime(&tmp.0.join("web.prev"), 8 * 86_400);
        write_file(
            &tmp.0.join("web.pre-symlink/app.js"),
            b"recent",
            Some(3 * 86_400),
        );
        set_old_mtime(&tmp.0.join("web.pre-symlink"), 3 * 86_400);

        let mut warnings = Vec::new();
        let dry = sweep_releases(&tmp.0, 2, false, SystemTime::now(), &mut warnings)
            .expect("dry-run releases");
        assert_eq!(dry.pruned_releases, vec!["pre-upgrade-stale", "v1-old"]);
        assert_eq!(dry.pruned_web_extracted, vec!["v1-old"]);
        assert_eq!(dry.pruned_legacy_web, vec!["web.prev"]);
        assert!(tmp.0.join("releases/v1-old").exists());
        assert!(tmp.0.join("web.prev").exists());

        let applied = sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings)
            .expect("apply releases");
        assert_eq!(applied.pruned_releases, vec!["pre-upgrade-stale", "v1-old"]);
        assert!(!tmp.0.join("releases/v1-old").exists());
        assert!(!tmp.0.join("releases/pre-upgrade-stale").exists());
        assert!(!tmp.0.join("web-extracted/v1-old").exists());
        assert!(!tmp.0.join("web.prev").exists());
        assert!(tmp.0.join("web.pre-symlink").exists());

        // Mandatory retained tags remain intact.
        for kept in [
            "v2-prev",
            "v3-target",
            "v4-recent",
            "v5-curr",
            "pre-upgrade-recent",
        ] {
            assert!(tmp.0.join("releases").join(kept).is_dir(), "missing {kept}");
        }
        assert!(outside.0.join("precious.txt").exists());
    }

    #[test]
    fn release_gc_fails_closed_on_corrupt_upgrade_state_and_broken_web_link() {
        let tmp = TempDir::new("fail_closed");
        create_release(&tmp.0, "v1", true, Some(40 * 86_400));
        create_release(&tmp.0, "v2", true, Some(30 * 86_400));
        create_release(&tmp.0, "v3", true, Some(20 * 86_400));
        write_file(&tmp.0.join("upgrade-state.json"), b"{bad json", None);

        let mut warnings = Vec::new();
        let res = sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings)
            .expect("corrupt state");
        assert_eq!(res.skipped_reason.as_deref(), Some("corrupt_upgrade_state"));
        assert!(tmp.0.join("releases/v1").exists());

        // Fix upgrade-state.json, leave `web` symlink dangling -> legacy web.prev must stay!
        write_file(
            &tmp.0.join("upgrade-state.json"),
            br#"{"current_version":"v3","previous_version":"v2"}"#,
            None,
        );
        symlink("releases/v2", tmp.0.join("previous")).expect("previous link");
        symlink("web-extracted/missing", tmp.0.join("web")).expect("dangling web link");
        write_file(&tmp.0.join("web.prev/app.js"), b"keep", Some(30 * 86_400));
        set_old_mtime(&tmp.0.join("web.prev"), 30 * 86_400);

        let applied = sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings)
            .expect("apply with dangling web link");
        assert!(applied.pruned_legacy_web.is_empty());
        assert!(tmp.0.join("web.prev").exists());
    }

    #[test]
    fn artifact_gc_fails_closed_without_db_and_preserves_active_jobs_and_digests() {
        let tmp = TempDir::new("artifacts");
        let art = tmp.0.join("node-artifacts");
        let res = tmp.0.join("node-results");

        let active_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let manifest_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let orphan_hex = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        write_file(
            &art.join("registry-manifest.json"),
            format!("{{\"registry\":\"sha256:{manifest_hex}\"}}").as_bytes(),
            Some(30 * 86_400),
        );
        write_file(
            &art.join("sha256/01").join(active_hex),
            b"active",
            Some(30 * 86_400),
        );
        write_file(
            &art.join("sha256/aa").join(manifest_hex),
            b"manifest",
            Some(30 * 86_400),
        );
        write_file(
            &art.join("sha256/bb").join(orphan_hex),
            b"orphan-blob",
            Some(30 * 86_400),
        );
        write_file(&art.join(".tmp/stale-part"), b"tmp", Some(30 * 86_400));
        write_file(
            &art.join("job-orphan-88/payload.bin"),
            b"old-job-art",
            Some(30 * 86_400),
        );
        set_old_mtime(&art.join("job-orphan-88"), 30 * 86_400);
        write_file(
            &art.join("job-active-01/payload.bin"),
            b"active-job-art",
            Some(30 * 86_400),
        );
        set_old_mtime(&art.join("job-active-01"), 30 * 86_400);
        write_file(
            &res.join("job-active-01.2/meta.json"),
            b"{}",
            Some(30 * 86_400),
        );
        set_old_mtime(&res.join("job-active-01.2"), 30 * 86_400);
        write_file(
            &res.join("job-orphan-99.1/meta.json"),
            b"{}",
            Some(30 * 86_400),
        );
        set_old_mtime(&res.join("job-orphan-99.1"), 30 * 86_400);

        // Fail-closed when active_refs is None (--disk-only / DB down).
        let mut warnings = Vec::new();
        let skipped = sweep_artifacts(&art, &res, 7, true, None, SystemTime::now(), &mut warnings)
            .expect("fail-closed");
        assert_eq!(skipped.skipped_reason.as_deref(), Some("db_unavailable"));
        assert!(art.join("sha256/bb").join(orphan_hex).exists());
        assert!(res.join("job-orphan-99.1").exists());
        assert!(art.join("job-orphan-88").exists());

        // With active DB refs: only unreferenced >7d orphan blob/result/job/tmp removed.
        let mut active_refs = ActiveRemoteJobRefs::default();
        active_refs.job_ids.insert("job-active-01".to_string());
        active_refs
            .artifact_digests
            .insert(format!("sha256:{active_hex}"));

        let cleaned = sweep_artifacts(
            &art,
            &res,
            7,
            true,
            Some(&active_refs),
            SystemTime::now(),
            &mut warnings,
        )
        .expect("apply artifact gc");
        assert_eq!(cleaned.pruned_results, vec!["job-orphan-99.1"]);
        assert_eq!(
            cleaned.pruned_artifacts,
            vec![
                "job-orphan-88".to_string(),
                format!("sha256/bb/{orphan_hex}"),
            ]
        );
        assert_eq!(cleaned.pruned_tmp_entries, 1);

        assert!(art.join("sha256/01").join(active_hex).exists());
        assert!(art.join("sha256/aa").join(manifest_hex).exists());
        assert!(art.join("job-active-01").exists());
        assert!(!art.join("job-orphan-88").exists());
        assert!(!art.join("sha256/bb").join(orphan_hex).exists());
        assert!(res.join("job-active-01.2").exists());
        assert!(!res.join("job-orphan-99.1").exists());
    }

    #[test]
    fn release_gc_releases_upgrade_lock_immediately_and_cleans_stale_trash() {
        let tmp = TempDir::new("lock_scope");
        create_release(&tmp.0, "v1-old", true, Some(40 * 86_400));
        create_release(&tmp.0, "v2-mid", true, Some(30 * 86_400));
        create_release(&tmp.0, "v3-curr", true, Some(20 * 86_400));

        // Seed stale (>1h) and fresh (<1h) leftover `.gc-trash-*` directories.
        write_file(
            &tmp.0.join("releases/.gc-trash-999-1-old/spawn"),
            b"stale-trash",
            Some(7_200),
        );
        set_old_mtime(&tmp.0.join("releases/.gc-trash-999-1-old"), 7_200);
        write_file(
            &tmp.0.join("releases/.gc-trash-999-2-live/spawn"),
            b"live-trash",
            Some(30),
        );
        set_old_mtime(&tmp.0.join("releases/.gc-trash-999-2-live"), 30);

        let mut warnings = Vec::new();
        let applied = sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings)
            .expect("apply releases");
        assert_eq!(applied.pruned_releases, vec!["v1-old"]);
        assert!(!tmp.0.join("releases/v1-old").exists());
        assert!(!tmp.0.join("releases/.gc-trash-999-1-old").exists());
        assert!(tmp.0.join("releases/.gc-trash-999-2-live").exists());

        // No `.gc-trash-*` created by this pid remains.
        let own_prefix = format!("{GC_TRASH_PREFIX}{}-", std::process::id());
        for dir in [
            tmp.0.join("releases"),
            tmp.0.join("web-extracted"),
            tmp.0.clone(),
        ] {
            if let Ok(entries) = fs::read_dir(dir) {
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    assert!(!name.starts_with(&own_prefix), "leftover trash {name}");
                }
            }
        }

        // `self-upgrade.lock` is released immediately after `sweep_releases` returns.
        let lock_check = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(tmp.0.join("self-upgrade.lock"))
            .expect("open lock after sweep_releases");
        lock_check
            .try_lock()
            .expect("self-upgrade.lock must be unlocked immediately after release phase");
    }

    #[test]
    fn confirm_still_expired_skips_blob_touched_after_scan() {
        let tmp = TempDir::new("restat_fresh");
        let art = tmp.0.join("node-artifacts");
        let hex = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let shard = art.join("sha256/cc");
        let blob = shard.join(hex);
        write_file(&blob, b"blob-bytes", Some(10 * 86_400));
        let shard_canon = fs::canonicalize(&shard).expect("canon shard");
        let retention = Duration::from_hours(168);

        assert!(
            confirm_still_expired_before_delete(&shard_canon, &blob, retention, false)
                .expect("still expired check")
                .is_some()
        );

        // Concurrent integrator touch refreshes mtime before actual unlink.
        OpenOptions::new()
            .write(true)
            .open(&blob)
            .expect("open blob")
            .set_modified(SystemTime::now())
            .expect("touch mtime");

        assert!(
            confirm_still_expired_before_delete(&shard_canon, &blob, retention, false)
                .expect("fresh check after touch")
                .is_none(),
            "refreshed blob must not be unlinked"
        );
    }
}
