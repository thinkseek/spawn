//! Path primitives, release GC, trash staging, and node-artifacts/results CAS GC.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde_json::Value;
use spawn_postgres::{ActiveRemoteJobRefs, NodeRelease};

use super::{ArtifactGcOutcome, ReleaseGcOutcome};

pub(super) const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
pub(super) const GC_TRASH_PREFIX: &str = ".gc-trash-";
pub(crate) const RELEASE_GC_LOCK_FILE: &str = ".release-gc.lock";

const GC_TRASH_STALE_SECS: u64 = 3_600;
const PRE_UPGRADE_RETENTION_SECS: u64 = 14 * 86_400;
const LEGACY_WEB_RETENTION_SECS: u64 = 7 * 86_400;
static TRASH_SEQ: AtomicU64 = AtomicU64::new(1);

// --- Shared Path & Descriptor Walk Primitives ---

fn is_single_normal_name(name: &OsStr) -> Option<String> {
    let mut comps = Path::new(name).components();
    let Some(Component::Normal(norm)) = comps.next() else {
        return None;
    };
    comps
        .next()
        .is_none()
        .then(|| norm.to_str().map(str::to_string))
        .flatten()
}

fn canonical_real_dir(
    canonical_root: &Path,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<PathBuf>, String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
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
    match fs::symlink_metadata(&child) {
        Ok(meta) => Ok(Some((label, child, meta))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("stat {}: {err}", child.display())),
    }
}

fn verified_children(
    parent_canon: &Path,
    parent_dir: &Path,
) -> Result<Vec<(String, PathBuf, fs::Metadata)>, String> {
    let mut out = Vec::new();
    for entry in fs::read_dir(parent_dir)
        .map_err(|err| format!("read_dir {}: {err}", parent_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        if let Some(child) = verified_child_path(parent_canon, parent_dir, &entry.file_name())? {
            out.push(child);
        }
    }
    Ok(out)
}

pub(super) struct Entry<'a> {
    pub(super) path: &'a Path,
    pub(super) stat: &'a Stat,
    pub(super) same_fs: bool,
}

impl Entry<'_> {
    pub(super) fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.stat.st_mode)
    }

    pub(super) fn size(&self) -> u64 {
        u64::try_from(self.stat.st_size).unwrap_or(0)
    }

    pub(super) fn modified(&self) -> SystemTime {
        let nanos = u32::try_from(self.stat.st_mtime_nsec).unwrap_or(0);
        u64::try_from(self.stat.st_mtime)
            .ok()
            .and_then(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos)))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WalkFault;

pub(super) fn walk_fd(
    dir: &Path,
    meta: &fs::Metadata,
    visit: &mut dyn FnMut(&Entry<'_>) -> bool,
) -> Result<(), WalkFault> {
    let top = File::from(rustix::fs::open(dir, DIR_FLAGS, Mode::empty()).map_err(|_| WalkFault)?);
    let root = rustix::fs::fstat(&top).map_err(|_| WalkFault)?;
    if !top
        .metadata()
        .is_ok_and(|now| (now.dev(), now.ino()) == (meta.dev(), meta.ino()))
    {
        return Err(WalkFault);
    }
    walk_at(&top, dir, &root, visit)
}

fn walk_at(
    dir: &File,
    shown: &Path,
    root: &Stat,
    visit: &mut dyn FnMut(&Entry<'_>) -> bool,
) -> Result<(), WalkFault> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(|_| WalkFault)? {
        let name = entry.map_err(|_| WalkFault)?.file_name().to_owned();
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    for name in names {
        let path = shown.join(OsStr::from_bytes(name.as_bytes()));
        let stat = match rustix::fs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(_) => return Err(WalkFault),
        };
        let entry = Entry {
            path: &path,
            stat: &stat,
            same_fs: stat.st_dev == root.st_dev,
        };
        if !(visit(&entry) && entry.same_fs && entry.kind() == FileType::Directory) {
            continue;
        }
        let child = match rustix::fs::openat(dir, name.as_c_str(), DIR_FLAGS, Mode::empty()) {
            Ok(child) => File::from(child),
            Err(Errno::NOENT) => continue,
            Err(_) => return Err(WalkFault),
        };
        if !same_entry(&child, &stat) {
            return Err(WalkFault);
        }
        walk_at(&child, &path, root, visit)?;
    }
    Ok(())
}

pub(super) fn same_entry(file: &File, stat: &Stat) -> bool {
    rustix::fs::fstat(file).is_ok_and(|now| (now.st_dev, now.st_ino) == (stat.st_dev, stat.st_ino))
}

fn tree_bytes_no_follow(path: &Path, meta: &fs::Metadata) -> u64 {
    if meta.file_type().is_symlink() {
        return 0;
    }
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0_u64;
    let _ = walk_fd(path, meta, &mut |entry| {
        if entry.same_fs && entry.kind() == FileType::RegularFile {
            total = total.saturating_add(entry.size());
        }
        true
    });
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
        if let Ok(m) = fs::symlink_metadata(entry.path())
            && let Ok(mod_t) = m.modified()
        {
            newest = newest.max(mod_t);
        }
    }
    newest
}

fn age_exceeds(now: SystemTime, mtime: SystemTime, threshold: Duration) -> bool {
    now.duration_since(mtime).is_ok_and(|age| age > threshold)
}

pub(super) fn age_within(now: SystemTime, mtime: SystemTime, threshold: Duration) -> bool {
    !age_exceeds(now, mtime, threshold)
}

fn check_parent(parent_canon: &Path, child: &Path) -> Result<(), String> {
    let parent = child
        .parent()
        .ok_or_else(|| format!("path without parent: {}", child.display()))?;
    let canon_parent = fs::canonicalize(parent)
        .map_err(|err| format!("canonicalize {}: {err}", parent.display()))?;
    if canon_parent != parent_canon {
        return Err(format!("escaped parent boundary for {}", child.display()));
    }
    Ok(())
}

fn verify_non_symlink_under_parent(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", child.display()));
    }
    check_parent(parent_canon, child)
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

// --- Release Retention, Lock, and Trash Staging ---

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
        Err(err) if err.kind() == ErrorKind::NotFound && !apply => return Ok(None),
        Err(err) if err.kind() != ErrorKind::NotFound => {
            return Err(TryLockOutcome::Error(format!(
                "stat {}: {err}",
                lock_path.display()
            )));
        }
        _ => {}
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    if apply {
        opts.create(true).truncate(false);
    }
    let file = opts
        .open(&lock_path)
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
    let comps: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    comps.windows(2).find_map(|w| {
        (w[0] == segment && !w[1].is_empty() && !w[1].starts_with('.')).then(|| w[1].to_string())
    })
}

fn collect_symlink_release_tags(
    rsi_dir: &Path,
    canonical_rsi: &Path,
    retained: &mut BTreeSet<String>,
) {
    let mut add = |p: &Path| {
        for seg in ["releases", "web-extracted"] {
            if let Some(tag) = extract_tag_after_segment(p, seg) {
                retained.insert(tag);
            }
        }
    };
    for link_name in ["current", "previous", "web"] {
        let link_path = rsi_dir.join(link_name);
        if !fs::symlink_metadata(&link_path).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        if let Ok(raw) = fs::read_link(&link_path) {
            add(&raw);
        }
        if let Ok(canon) = fs::canonicalize(&link_path)
            && canon.starts_with(canonical_rsi)
        {
            add(&canon);
        }
    }
}

fn read_upgrade_state_tags(
    rsi_dir: &Path,
    retained: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let state_path = rsi_dir.join("upgrade-state.json");
    let meta = match fs::symlink_metadata(&state_path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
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
        if let Some(Value::String(tag)) = map.get(key)
            && !tag.trim().is_empty()
        {
            retained.insert(tag.trim().to_string());
        }
    }
    Ok(true)
}

fn is_valid_dir_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        && fs::metadata(path).is_ok_and(|m| m.is_dir())
}

pub(super) struct StagedTrash {
    parent_canon: PathBuf,
    pub(super) trash_path: PathBuf,
}

pub(super) fn detach_verified_dir(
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
    let trash_path = parent.join(format!(
        "{GC_TRASH_PREFIX}{}-{seq}-{label}",
        std::process::id()
    ));
    fs::rename(child, &trash_path).map_err(|err| {
        format!(
            "rename {} -> {}: {err}",
            child.display(),
            trash_path.display()
        )
    })?;
    let trash_handle = OpenOptions::new()
        .read(true)
        .open(&trash_path)
        .map_err(|err| {
            format!(
                "open staged trash {} for mtime reset: {err}",
                trash_path.display()
            )
        })?;
    trash_handle
        .set_modified(SystemTime::now())
        .map_err(|err| {
            format!(
                "reset mtime of staged trash {}: {err}",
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
        Ok(e) => e,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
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

pub(super) fn sweep_stale_trash_roots(
    canonical_rsi: &Path,
    rsi_dir: &Path,
    now: SystemTime,
    apply: bool,
    freed_bytes: &mut u64,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    for sub in ["releases", "web-extracted"] {
        let dir = rsi_dir.join(sub);
        if let Some(canon) = canonical_real_dir(canonical_rsi, &dir, warnings)? {
            sweep_stale_trash_in_dir(&canon, &dir, now, apply, freed_bytes)?;
        }
    }
    sweep_stale_trash_in_dir(canonical_rsi, rsi_dir, now, apply, freed_bytes)
}

// --- Release Sweep ---

struct ReleaseSweepCtx<'a> {
    rsi_dir: &'a Path,
    canonical_rsi: &'a Path,
    keep_releases: usize,
    apply: bool,
    now: SystemTime,
}

type SubdirEntry = (String, PathBuf, fs::Metadata, SystemTime);

fn collect_real_subdirs(
    ctx: &ReleaseSweepCtx<'_>,
    sub: &str,
    label: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<(PathBuf, Vec<SubdirEntry>)>, String> {
    let dir = ctx.rsi_dir.join(sub);
    let Some(canon) = canonical_real_dir(ctx.canonical_rsi, &dir, warnings)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for (tag, path, meta) in verified_children(&canon, &dir)? {
        if tag.starts_with('.') {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            warnings.push(format!(
                "skipping non-dir/symlink {label} entry {}",
                path.display()
            ));
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        out.push((tag, path, meta, mtime));
    }
    Ok(Some((canon, out)))
}

fn stage_prunable_releases(
    ctx: &ReleaseSweepCtx<'_>,
    retained: &mut BTreeSet<String>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    if let Some((canon, mut entries)) = collect_real_subdirs(ctx, "releases", "release", warnings)?
    {
        entries.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
        for (idx, (tag, _, _, mtime)) in entries.iter().enumerate() {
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
        for (tag, path, meta, _) in entries {
            if !retained.contains(&tag) {
                detach_verified_dir(&canon, &path, &meta, &tag, ctx.apply, dry_paths, staged)?;
                out.pruned_releases.push(tag);
            }
        }
    }
    if let Some((canon, mut entries)) =
        collect_real_subdirs(ctx, "web-extracted", "web-extracted", warnings)?
    {
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (tag, path, meta, _) in entries {
            if !retained.contains(&tag) {
                detach_verified_dir(&canon, &path, &meta, &tag, ctx.apply, dry_paths, staged)?;
                out.pruned_web_extracted.push(tag);
            }
        }
    }
    if is_valid_dir_symlink(&ctx.rsi_dir.join("web"))
        && is_valid_dir_symlink(&ctx.rsi_dir.join("previous"))
    {
        for legacy in ["web.prev", "web.pre-symlink"] {
            let Some((name, path, meta)) =
                verified_child_path(ctx.canonical_rsi, ctx.rsi_dir, OsStr::new(legacy))?
            else {
                continue;
            };
            if !meta.file_type().is_symlink()
                && meta.is_dir()
                && age_exceeds(
                    ctx.now,
                    meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    Duration::from_secs(LEGACY_WEB_RETENTION_SECS),
                )
            {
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
    }
    Ok(())
}

pub(super) fn sweep_releases(
    rsi_dir: &Path,
    keep_releases: usize,
    apply: bool,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<ReleaseGcOutcome, String> {
    let rsi_meta = match fs::symlink_metadata(rsi_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(ReleaseGcOutcome {
                skipped_reason: Some("rsi_dir_missing".to_string()),
                ..Default::default()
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
                ..Default::default()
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
            ..Default::default()
        });
    }
    let ctx = ReleaseSweepCtx {
        rsi_dir,
        canonical_rsi: &canonical_rsi,
        keep_releases,
        apply,
        now,
    };
    let (mut out, mut dry_paths, mut staged) =
        (ReleaseGcOutcome::default(), Vec::new(), Vec::new());
    stage_prunable_releases(
        &ctx,
        &mut retained,
        &mut out,
        &mut dry_paths,
        &mut staged,
        warnings,
    )?;
    drop(lock_guard);
    for item in staged {
        let meta = match fs::symlink_metadata(&item.trash_path) {
            Ok(m) => m,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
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

// --- Node Artifacts & Results CAS GC ---

pub(crate) struct ReleaseGcLock {
    _file: File,
}

pub(crate) fn acquire_release_gc_lock(cas_root: &Path) -> Result<ReleaseGcLock, String> {
    fs::create_dir_all(cas_root)
        .map_err(|err| format!("create artifacts root {}: {err}", cas_root.display()))?;
    let lock_path = cas_root.join(RELEASE_GC_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
        .open(&lock_path)
        .map_err(|err| format!("open release-gc lock {}: {err}", lock_path.display()))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|err| format!("flock release-gc lock {}: {err}", lock_path.display()))?;
    Ok(ReleaseGcLock { _file: file })
}

pub(super) struct ArtifactSweepCtx<'a> {
    pub(super) retention: Duration,
    pub(super) apply: bool,
    pub(super) refs: &'a ActiveRemoteJobRefs,
    pub(super) now: SystemTime,
}

fn collect_digests_from_text(text: &str, out: &mut BTreeSet<String>) {
    for algo in ["sha256:", "blake3:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(algo) {
            let after = &rest[pos + algo.len()..];
            if after.len() >= 64 && after[..64].bytes().all(|b| b.is_ascii_hexdigit()) {
                out.insert(format!("{algo}{}", after[..64].to_ascii_lowercase()));
            }
            rest = after;
        }
    }
}

fn protect_registry_manifest(
    artifacts_dir: &Path,
    protected: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let manifest_path = artifacts_dir.join("registry-manifest.json");
    let meta = match fs::symlink_metadata(&manifest_path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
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

pub(super) fn confirm_still_expired_before_delete(
    parent_canon: &Path,
    path: &Path,
    retention: Duration,
    dir_mode: bool,
) -> Result<Option<fs::Metadata>, String> {
    check_parent(parent_canon, path)?;
    let fresh_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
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
    Ok(age_exceeds(SystemTime::now(), fresh_mtime, retention).then_some(fresh_meta))
}

fn maybe_delete_expired(
    ctx: &ArtifactSweepCtx<'_>,
    parent_canon: &Path,
    path: &Path,
    meta: fs::Metadata,
    dir_mode: bool,
) -> Result<Option<u64>, String> {
    let delete_meta = if ctx.apply {
        let Some(fresh) =
            confirm_still_expired_before_delete(parent_canon, path, ctx.retention, dir_mode)?
        else {
            return Ok(None);
        };
        fresh
    } else {
        meta
    };
    remove_verified_entry(parent_canon, path, &delete_meta, ctx.apply).map(Some)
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
        for (_, path, meta) in verified_children(&cache_canon, &cache_dir)? {
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let mut entry_digests = BTreeSet::new();
            if let Ok(text) = fs::read_to_string(&path) {
                collect_digests_from_text(&text, &mut entry_digests);
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if entry_digests
                .iter()
                .any(|d| ctx.refs.artifact_digests.contains(d))
                || age_within(ctx.now, mtime, ctx.retention)
            {
                protected.extend(entry_digests);
                continue;
            }
            if let Some(bytes) = maybe_delete_expired(ctx, &cache_canon, &path, meta, false)? {
                out.freed_bytes = out.freed_bytes.saturating_add(bytes);
                out.pruned_cache_entries += 1;
            } else {
                protected.extend(entry_digests);
            }
        }
    }
    let tmp_dir = artifacts_dir.join(".tmp");
    if let Some(tmp_canon) = canonical_real_dir(artifacts_canon, &tmp_dir, warnings)? {
        for (_, path, meta) in verified_children(&tmp_canon, &tmp_dir)? {
            if !meta.file_type().is_symlink()
                && age_exceeds(
                    ctx.now,
                    max_dir_mtime_no_follow(&path, &meta),
                    ctx.retention,
                )
                && let Some(bytes) = maybe_delete_expired(ctx, &tmp_canon, &path, meta, true)?
            {
                out.freed_bytes = out.freed_bytes.saturating_add(bytes);
                out.pruned_tmp_entries += 1;
            }
        }
    }
    Ok(())
}

pub(super) fn prune_artifact_blobs(
    ctx: &ArtifactSweepCtx<'_>,
    art_canon: &Path,
    artifacts_dir: &Path,
    protected: &BTreeSet<String>,
    release: Option<&NodeRelease>,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    for algo in ["sha256", "blake3"] {
        let algo_dir = artifacts_dir.join(algo);
        let Some(algo_canon) = canonical_real_dir(art_canon, &algo_dir, warnings)? else {
            continue;
        };
        for (shard_name, shard_path, shard_meta) in verified_children(&algo_canon, &algo_dir)? {
            if shard_meta.file_type().is_symlink() || !shard_meta.is_dir() {
                continue;
            }
            let shard_canon = fs::canonicalize(&shard_path)
                .map_err(|err| format!("canonicalize {}: {err}", shard_path.display()))?;
            for (hex, blob_path, blob_meta) in verified_children(&shard_canon, &shard_path)? {
                if blob_meta.file_type().is_symlink() || !blob_meta.is_file() {
                    continue;
                }
                let digest = format!("{algo}:{}", hex.to_ascii_lowercase());
                if protected.contains(&digest)
                    || release.is_some_and(|r| r.asset_digests().any(|d| d == digest.as_str()))
                {
                    continue;
                }
                let mtime = blob_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if age_exceeds(ctx.now, mtime, ctx.retention)
                    && let Some(bytes) =
                        maybe_delete_expired(ctx, &shard_canon, &blob_path, blob_meta, false)?
                {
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

fn canonical_root_if_dir(
    dir: &Path,
    label: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<PathBuf>, String> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        warnings.push(format!(
            "refusing non-dir/symlink {label} {}",
            dir.display()
        ));
        return Ok(None);
    }
    fs::canonicalize(dir)
        .map(Some)
        .map_err(|err| format!("canonicalize {}: {err}", dir.display()))
}

fn prune_job_keyed_children(
    ctx: &ArtifactSweepCtx<'_>,
    canon: &Path,
    dir: &Path,
    skip_reserved: bool,
    pruned: &mut Vec<String>,
    freed_bytes: &mut u64,
) -> Result<(), String> {
    for (name, path, meta) in verified_children(canon, dir)? {
        if name.starts_with('.')
            || meta.file_type().is_symlink()
            || (skip_reserved
                && matches!(
                    name.as_str(),
                    "registry-manifest.json" | "sha256" | "blake3" | RELEASE_GC_LOCK_FILE
                ))
            || ctx.refs.job_ids.contains(job_id_of_result_entry(&name))
        {
            continue;
        }
        if age_exceeds(
            ctx.now,
            max_dir_mtime_no_follow(&path, &meta),
            ctx.retention,
        ) {
            let bytes = remove_verified_entry(canon, &path, &meta, ctx.apply)?;
            *freed_bytes = freed_bytes.saturating_add(bytes);
            pruned.push(name);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // sweep inputs are independent and passed positionally by the GC orchestrator/tests
pub(crate) fn sweep_artifacts(
    artifacts_dir: &Path,
    results_dir: &Path,
    artifact_retention_days: u64,
    apply: bool,
    active_refs: Option<&ActiveRemoteJobRefs>,
    release: Option<&NodeRelease>,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<ArtifactGcOutcome, String> {
    let Some(refs) = active_refs else {
        return Ok(ArtifactGcOutcome {
            skipped_reason: Some("db_unavailable".to_string()),
            ..Default::default()
        });
    };
    let ctx = ArtifactSweepCtx {
        retention: Duration::from_secs(artifact_retention_days.saturating_mul(86_400)),
        apply,
        refs,
        now,
    };
    let mut out = ArtifactGcOutcome::default();
    if let Some(res_canon) = canonical_root_if_dir(results_dir, "results_dir", warnings)? {
        prune_job_keyed_children(
            &ctx,
            &res_canon,
            results_dir,
            false,
            &mut out.pruned_results,
            &mut out.freed_bytes,
        )?;
    }
    if let Some(art_canon) = canonical_root_if_dir(artifacts_dir, "artifacts_dir", warnings)? {
        let mut protected = ctx.refs.artifact_digests.clone();
        if protect_registry_manifest(artifacts_dir, &mut protected)? {
            if let Some(rel) = release {
                protected.extend(rel.asset_digests().map(str::to_string));
            }
            sweep_artifacts_cache_and_tmp(
                &ctx,
                &art_canon,
                artifacts_dir,
                &mut protected,
                &mut out,
                warnings,
            )?;
            prune_artifact_blobs(
                &ctx,
                &art_canon,
                artifacts_dir,
                &protected,
                release,
                &mut out,
                warnings,
            )?;
            prune_job_keyed_children(
                &ctx,
                &art_canon,
                artifacts_dir,
                true,
                &mut out.pruned_artifacts,
                &mut out.freed_bytes,
            )?;
        } else {
            warnings
                .push("unreadable registry-manifest.json; skipping node-artifacts GC".to_string());
            out.skipped_reason = Some("corrupt_registry_manifest".to_string());
        }
    }
    out.pruned_results.sort();
    out.pruned_artifacts.sort();
    Ok(out)
}
