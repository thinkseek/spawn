//! `/api/fleet`'s `health.storage`: disk usage, growth forecasts, and tmpfs Cargo build targets.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

use super::err;
use super::lock::lock;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use crate::storage::{
    SharedCacheSizes, Sizes, WORKSPACE_BREAKDOWN_MAX_ENTRIES, WorkspaceBreakdown, archive,
    archive_path, is_cachedir_tagged, projects_path, shared_caches_with, walk, workspace_breakdown,
    workspaces,
};

pub(crate) const READ_EVERY_MS: i64 = 600_000;
const DAY_MS: i64 = 86_400_000;
const GROWTH_WINDOW_MS: i64 = 7 * DAY_MS;
const GROWTH_MIN_MS: i64 = DAY_MS;
const BEFORE_MS: i64 = 3_600_000;
pub(crate) const TMPFS_DEPTH: usize = 3;
pub(crate) const TMPFS_DIRS_MAX: usize = 4096;
pub(crate) const TMPFS_ENTRIES_MAX: usize = 100_000;

#[cfg(test)]
pub(crate) const TESTS_TMPFS: &str = "/nonexistent/spawn-tests-tmpfs";

fn host_tmpfs_root() -> PathBuf {
    crate::env_value("SPAWN_ALERT_TMPFS_PATH").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

pub(crate) fn tmpfs_root() -> PathBuf {
    #[cfg(test)]
    {
        PathBuf::from(TESTS_TMPFS)
    }
    #[cfg(not(test))]
    {
        host_tmpfs_root()
    }
}

#[cfg(test)]
pub(crate) fn watched_host_paths() -> Vec<PathBuf> {
    vec![PathBuf::from("/tmp"), host_tmpfs_root()]
}

#[cfg(test)]
fn refuse_a_watched_host_path(root: &Path) {
    let resolved = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let looked = resolved(root);
    for watched in watched_host_paths() {
        assert!(
            !resolved(&watched).starts_with(&looked),
            "a test looked for build directories under {}, which reads the host's {}: pass \
             a sandbox of the test's own",
            root.display(),
            watched.display()
        );
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Bound {
    pub(crate) dirs: usize,
    pub(crate) entries: usize,
}

pub(crate) const TMPFS_BOUND: Bound = Bound {
    dirs: TMPFS_DIRS_MAX,
    entries: TMPFS_ENTRIES_MAX,
};

struct Budget {
    left: Bound,
    spent: bool,
}

impl Budget {
    fn dir(&mut self) -> bool {
        Self::take(&mut self.left.dirs, &mut self.spent)
    }

    fn entry(&mut self) -> bool {
        Self::take(&mut self.left.entries, &mut self.spent)
    }

    fn take(left: &mut usize, spent: &mut bool) -> bool {
        if *left == 0 {
            *spent = true;
            return false;
        }
        *left -= 1;
        true
    }
}

fn measure(dir: &Path, budget: &mut Budget) -> (Sizes, bool) {
    let mut sizes = Sizes::default();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        if !budget.dir() {
            return (sizes, false);
        }
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            if !budget.entry() {
                return (sizes, false);
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file()
                && let Ok(metadata) = entry.metadata()
            {
                sizes.bytes = sizes.bytes.saturating_add(metadata.len());
                sizes.files += 1;
            }
        }
    }
    (sizes, true)
}

pub(crate) fn tmpfs_build_targets(root: &Path) -> Value {
    tmpfs_build_targets_within(root, TMPFS_BOUND)
}

pub(crate) fn tmpfs_build_targets_within(root: &Path, bound: Bound) -> Value {
    #[cfg(test)]
    refuse_a_watched_host_path(root);
    let mut budget = Budget {
        left: bound,
        spent: false,
    };
    let mut found: Vec<(PathBuf, Sizes, bool)> = Vec::new();
    let mut pending: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    'look: while let Some((dir, depth)) = pending.pop() {
        if !budget.dir() {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !budget.entry() {
                break 'look;
            }
            if !entry.file_type().is_ok_and(|k| k.is_dir()) {
                continue;
            }
            let child = entry.path();
            if is_cachedir_tagged(&child) {
                let (sizes, whole) = measure(&child, &mut budget);
                found.push((child, sizes, !whole));
                if !whole {
                    break 'look;
                }
            } else if depth + 1 < TMPFS_DEPTH {
                pending.push((child, depth + 1));
            }
        }
    }
    found.sort_by(|(ap, a, _), (bp, b, _)| b.bytes.cmp(&a.bytes).then(ap.cmp(bp)));
    let (bytes, files) = found.iter().fold((0_u64, 0_u64), |(b, f), (_, s, _)| {
        (b.saturating_add(s.bytes), f.saturating_add(s.files))
    });
    json!({
        "root": root.display().to_string(),
        "bytes": bytes, "files": files, "partial": budget.spent,
        "targets": found.iter().map(|(path, sizes, partial)| json!({
            "path": path.display().to_string(), "bytes": sizes.bytes,
            "files": sizes.files, "partial": partial,
        })).collect::<Vec<_>>(),
    })
}

pub(crate) struct Kept {
    read_at_ms: i64,
    sizes: Value,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
static STORAGE_REFRESHING: AtomicBool = AtomicBool::new(false);
static COLD_FLIGHT: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

fn is_fresh(entry: &Kept, now_ms: i64) -> bool {
    (0..READ_EVERY_MS).contains(&now_ms.saturating_sub(entry.read_at_ms))
}

pub(crate) fn kept_or_read(
    kept: &Mutex<Option<Kept>>,
    now_ms: i64,
    read: impl FnOnce(i64) -> Result<Value, String>,
) -> Result<Value, String> {
    let mut kept = lock(kept);
    if let Some(sizes) = kept.as_ref().filter(|k| is_fresh(k, now_ms)) {
        return Ok(sizes.sizes.clone());
    }
    let sizes = read(now_ms)?;
    *kept = Some(Kept {
        read_at_ms: now_ms,
        sizes: sizes.clone(),
    });
    Ok(sizes)
}

pub(crate) struct Walked {
    pub(crate) root: Option<PathBuf>,
    pub(crate) archive: Sizes,
    pub(crate) workspaces: Sizes,
    pub(crate) projects_path: PathBuf,
    pub(crate) projects: Sizes,
    pub(crate) session_backups: Option<u64>,
    pub(crate) tmpfs_build_targets: Value,
    pub(crate) workspace_breakdown: Option<WorkspaceBreakdown>,
    pub(crate) shared_build_cache: Option<SharedCacheSizes>,
}

impl Walked {
    pub(crate) fn read(root: Option<&Path>, projects_path: PathBuf, tmpfs_root: &Path) -> Self {
        Self::read_with_env(root, projects_path, tmpfs_root, &crate::env_value)
    }

    pub(crate) fn read_with_env(
        root: Option<&Path>,
        projects_path: PathBuf,
        tmpfs_root: &Path,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        Self {
            root: root.map(Path::to_path_buf),
            archive: root.map(archive).unwrap_or_default(),
            workspaces: root.map(workspaces).unwrap_or_default(),
            projects: walk(&projects_path, &[]),
            projects_path,
            session_backups: crate::storage::session_backup_bytes(
                crate::storage::session_backup_status().as_deref(),
            ),
            tmpfs_build_targets: tmpfs_build_targets(tmpfs_root),
            workspace_breakdown: root
                .map(|dir| workspace_breakdown(dir, WORKSPACE_BREAKDOWN_MAX_ENTRIES)),
            shared_build_cache: shared_caches_with(root, lookup),
        }
    }
}

pub(crate) fn growth_of(bytes: u64, oldest: &Value, field: &str, read_at_ms: i64) -> Option<i64> {
    let elapsed = read_at_ms.saturating_sub(oldest["at_ms"].as_i64()?);
    if elapsed < GROWTH_MIN_MS {
        return None;
    }
    let appended = i128::from(bytes) - i128::from(oldest[field].as_i64()?);
    i64::try_from((appended * i128::from(DAY_MS)).div_euclid(i128::from(elapsed))).ok()
}

pub(crate) fn growth_parts(
    archive: Option<u64>,
    projects: u64,
    database: Option<u64>,
    carrying: &Value,
    read_at_ms: i64,
) -> Value {
    let part = |bytes: Option<u64>, field: &str| {
        bytes.and_then(|b| growth_of(b, &carrying[field], field, read_at_ms))
    };
    json!({
        "archive": part(archive, "archive_bytes"),
        "projects": part(Some(projects), "projects_bytes"),
        "database": part(database, "database_bytes"),
    })
}

const PARTS: [(&str, &str); 4] = [
    ("archive", "archive_bytes"),
    ("projects", "projects_bytes"),
    ("database", "database_bytes"),
    ("session_backups", "session_backup_bytes"),
];

pub(crate) fn session_backups_part(bytes: Option<u64>, carrying: &Value, read_at_ms: i64) -> Value {
    json!(bytes.and_then(|b| growth_of(
        b,
        &carrying["session_backup_bytes"],
        "session_backup_bytes",
        read_at_ms
    )))
}

pub(crate) fn growth_excluded(session_backups: Option<u64>) -> Vec<&'static str> {
    if session_backups.is_some() {
        Vec::new()
    } else {
        vec!["session_backups"]
    }
}

pub(crate) fn persistent_growth(parts: &Value, excluded: &[&str]) -> Option<i64> {
    PARTS
        .iter()
        .filter(|(part, _)| !excluded.contains(part))
        .try_fold(0_i64, |sum, (part, _)| {
            sum.checked_add(parts[*part].as_i64()?)
        })
}

pub(crate) fn growth_from(oldest: &Value) -> Option<i64> {
    oldest["at_ms"].as_i64()?.checked_add(GROWTH_MIN_MS)
}

pub(crate) fn growth_from_parts(carrying: &Value, rooted: bool) -> Value {
    Value::Object(
        PARTS
            .iter()
            .map(|(part, field)| {
                let from = (*part != "archive" || rooted)
                    .then(|| growth_from(&carrying[*field]))
                    .flatten();
                ((*part).to_string(), json!(from))
            })
            .collect(),
    )
}

pub(crate) fn persistent_from(carrying: &Value, excluded: &[&str]) -> Option<i64> {
    PARTS
        .iter()
        .filter(|(part, _)| !excluded.contains(part))
        .try_fold(i64::MIN, |latest, (_, field)| {
            Some(latest.max(growth_from(&carrying[*field])?))
        })
}

pub(crate) fn days_left(free: Option<u64>, growth: Option<i64>) -> Option<u64> {
    let growth = u64::try_from(growth?).ok().filter(|g| *g > 0)?;
    Some(free? / growth)
}

pub(crate) fn test_databases(readings: Vec<(&'static str, Result<Value, String>)>) -> Value {
    readings
        .into_iter()
        .map(|(role, reading)| match reading {
            Ok(r) => json!({
                "role": role, "name": r["name"], "bytes": r["bytes"], "schemas": r["schemas"],
            }),
            Err(error) => json!({
                "role": role, "name": null, "bytes": null, "schemas": null,
                "error": crate::alerts::scrub(&error),
            }),
        })
        .collect()
}

fn read_test_databases() -> Value {
    let passfile = crate::config::pg_passfile();
    test_databases(
        crate::alerts::test_database_urls()
            .into_iter()
            .map(|(role, url)| {
                (
                    role,
                    spawn_postgres::test_database_size_with_passfile(&url.0, passfile.as_deref())
                        .map_err(err),
                )
            })
            .collect(),
    )
}

fn workspace_breakdown_json(breakdown: &WorkspaceBreakdown) -> Value {
    json!({
        "workspace_count": breakdown.workspace_count, "total_bytes": breakdown.total_bytes,
        "repo_bytes": breakdown.repo_bytes, "git_bytes": breakdown.git_bytes,
        "build_cache_bytes": breakdown.build_cache_bytes, "files": breakdown.files,
        "truncated": breakdown.truncated,
        "workspaces": breakdown.workspaces.iter().map(|ws| json!({
            "name": ws.name, "total_bytes": ws.total_bytes, "repo_bytes": ws.repo_bytes,
            "git_bytes": ws.git_bytes, "build_cache_bytes": ws.build_cache_bytes,
            "files": ws.files, "truncated": ws.truncated,
        })).collect::<Vec<_>>(),
    })
}

fn shared_build_cache_json(cache: &SharedCacheSizes) -> Value {
    json!({
        "path": cache.path.display().to_string(), "bytes": cache.sizes.bytes,
        "files": cache.sizes.files, "enabled": cache.enabled,
    })
}

pub(crate) fn sizes(
    read_at_ms: i64,
    walked: &Walked,
    samples: &Value,
    database: &Value,
    tests: &Value,
) -> Value {
    let path = |p: &Path| p.display().to_string();
    let root = walked.root.as_deref();
    let mut parts = growth_parts(
        root.map(|_| walked.archive.bytes),
        walked.projects.bytes,
        database["bytes"].as_u64(),
        &samples["carrying"],
        read_at_ms,
    );
    parts["session_backups"] =
        session_backups_part(walked.session_backups, &samples["carrying"], read_at_ms);
    let excluded = growth_excluded(walked.session_backups);
    json!({
        "read_at_ms": read_at_ms,
        "archive": root.map(|r| json!({
            "path": path(&archive_path(r)), "bytes": walked.archive.bytes, "files": walked.archive.files,
        })),
        "projects": {
            "path": path(&walked.projects_path), "bytes": walked.projects.bytes,
            "files": walked.projects.files, "before": samples["before"]["projects_files"].as_u64(),
        },
        "workspaces": root.map(|r| json!({ "path": path(r), "bytes": walked.workspaces.bytes })),
        "workspace_breakdown": walked.workspace_breakdown.as_ref().map(workspace_breakdown_json),
        "shared_build_cache": walked.shared_build_cache.as_ref().map(shared_build_cache_json),
        "database": database.clone(),
        "test_databases": tests.clone(),
        "growth_bytes_per_day": parts["archive"],
        "growth_from_ms": root.and_then(|_| growth_from(&samples["carrying"]["archive_bytes"])),
        "persistent_growth_bytes_per_day": persistent_growth(&parts, &excluded),
        "persistent_from_ms": root.and_then(|_| persistent_from(&samples["carrying"], &excluded)),
        "growth_parts": parts,
        "growth_from_parts": growth_from_parts(&samples["carrying"], root.is_some()),
        "growth_excluded": excluded,
        "tmpfs_build_targets": walked.tmpfs_build_targets.clone(),
    })
}

pub(crate) fn with_free(mut sizes: Value, free: Option<u64>) -> Value {
    let days = days_left(free, sizes["persistent_growth_bytes_per_day"].as_i64());
    sizes["free_bytes"] = json!(free);
    sizes["days_left"] = json!(days);
    sizes
}

fn attach_host_info(sizes: Value, root: Option<&Path>) -> Value {
    let free = crate::disk::free_bytes(root.unwrap_or(Path::new("/"))).ok();
    let mut storage = with_free(sizes, free);
    let mut tiers = crate::disk::Tiers::read(root).json();
    for key in ["ram", "disks", "placement"] {
        storage[key] = tiers[key].take();
    }
    storage
}

fn read_storage_with_walked(
    store: &PostgresStore,
    read_at_ms: i64,
    walked: &Walked,
    tests: &Value,
) -> Result<Value, String> {
    let samples = store
        .host_storage(
            read_at_ms.saturating_sub(GROWTH_WINDOW_MS),
            read_at_ms.saturating_sub(BEFORE_MS),
        )
        .map_err(err)?;
    let database = store.database_size().map_err(err)?;
    Ok(sizes(read_at_ms, walked, &samples, &database, tests))
}

fn compute_storage_outside_pool(read_at_ms: i64, root: Option<&Path>) -> Result<Value, String> {
    let walked = Walked::read(root, projects_path(), &tmpfs_root());
    let tests = read_test_databases();
    let store = super::open_store()?;
    read_storage_with_walked(&store, read_at_ms, &walked, &tests)
}

struct ResetAtomic<'a>(&'a AtomicBool);
impl Drop for ResetAtomic<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ResetColdFlight<'a>(&'a Mutex<bool>, &'a Condvar);
impl Drop for ResetColdFlight<'_> {
    fn drop(&mut self) {
        *lock(self.0) = false;
        self.1.notify_all();
    }
}

pub(crate) fn report_for_fleet(now_ms: i64) -> Result<Value, String> {
    let root = crate::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let stale = match lock(&KEPT).as_ref() {
        Some(entry) if is_fresh(entry, now_ms) => {
            return Ok(attach_host_info(entry.sizes.clone(), root.as_deref()));
        }
        Some(entry) if !cfg!(test) => Some(entry.sizes.clone()),
        _ => None,
    };
    if let Some(stale_sizes) = stale {
        if STORAGE_REFRESHING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let bg_root = root.clone();
            if std::thread::Builder::new()
                .name("spawn-storage-refresh".to_string())
                .spawn(move || {
                    let _guard = ResetAtomic(&STORAGE_REFRESHING);
                    if let Ok(fresh) = compute_storage_outside_pool(now_ms, bg_root.as_deref()) {
                        *lock(&KEPT) = Some(Kept {
                            read_at_ms: now_ms,
                            sizes: fresh,
                        });
                    }
                })
                .is_err()
            {
                STORAGE_REFRESHING.store(false, Ordering::Release);
            }
        }
        return Ok(attach_host_info(stale_sizes, root.as_deref()));
    }

    let (flight_lock, flight_cond) = &COLD_FLIGHT;
    {
        let mut active = lock(flight_lock);
        while *active {
            active = flight_cond
                .wait(active)
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = lock(&KEPT).as_ref().filter(|k| is_fresh(k, now_ms)) {
                return Ok(attach_host_info(entry.sizes.clone(), root.as_deref()));
            }
        }
        *active = true;
    }
    let _cold_guard = ResetColdFlight(flight_lock, flight_cond);
    let fresh = compute_storage_outside_pool(now_ms, root.as_deref())?;
    *lock(&KEPT) = Some(Kept {
        read_at_ms: now_ms,
        sizes: fresh.clone(),
    });
    Ok(attach_host_info(fresh, root.as_deref()))
}

pub(crate) fn report(store: &PostgresStore, now_ms: i64) -> Result<Value, String> {
    let root = crate::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let sizes = kept_or_read(&KEPT, now_ms, |read_at_ms| {
        let walked = Walked::read(root.as_deref(), projects_path(), &tmpfs_root());
        let tests = read_test_databases();
        read_storage_with_walked(store, read_at_ms, &walked, &tests)
    })?;
    Ok(attach_host_info(sizes, root.as_deref()))
}

pub(crate) const STORAGE_TREE_CHILDREN_DEFAULT: usize = 32;
pub(crate) const STORAGE_TREE_CHILDREN_MAX: usize = 128;
const STORAGE_TREE_WALK_BUDGET: usize = 200_000;

struct TreeBudget {
    left: usize,
}

fn storage_tree_sizes(path: &Path, budget: &mut TreeBudget) -> (u64, u64, bool) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0, false);
    };
    if meta.file_type().is_symlink() {
        return (0, 0, false);
    }
    if meta.is_file() {
        return (meta.len(), 1, false);
    }
    let (mut bytes, mut files) = (0_u64, 0_u64);
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if budget.left == 0 {
                return (bytes, files, true);
            }
            budget.left -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file()
                && let Ok(m) = entry.metadata()
            {
                bytes = bytes.saturating_add(m.len());
                files = files.saturating_add(1);
            }
        }
    }
    (bytes, files, false)
}

fn storage_tree_dir_summary(path: &Path, budget: &mut TreeBudget) -> Value {
    let exists =
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
    let (bytes, files, truncated) = storage_tree_sizes(path, budget);
    json!({
        "path": path.display().to_string(),
        "exists": exists,
        "bytes": bytes,
        "files": files,
        "truncated": truncated,
    })
}

fn storage_tree_root(name: &str, path: &Path, limit: usize, budget: &mut TreeBudget) -> Value {
    let exists =
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
    let mut children: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let child = entry.path();
            let mut c = storage_tree_dir_summary(&child, budget);
            c["name"] = json!(entry.file_name().to_string_lossy());
            c["is_dir"] = json!(kind.is_dir());
            children.push(c);
        }
    }
    let bytes = children.iter().fold(0_u64, |acc, c| {
        acc.saturating_add(c["bytes"].as_u64().unwrap_or(0))
    });
    let files = children.iter().fold(0_u64, |acc, c| {
        acc.saturating_add(c["files"].as_u64().unwrap_or(0))
    });
    let walk_truncated = budget.left == 0
        || children
            .iter()
            .any(|c| c["truncated"].as_bool().unwrap_or(false));
    children.sort_by(|a, b| {
        let ab = a["bytes"].as_u64().unwrap_or(0);
        let bb = b["bytes"].as_u64().unwrap_or(0);
        bb.cmp(&ab)
            .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    let children_truncated = children.len() > limit;
    children.truncate(limit);
    json!({
        "name": name,
        "path": path.display().to_string(),
        "exists": exists,
        "bytes": bytes,
        "files": files,
        "truncated": walk_truncated,
        "children": children,
        "children_truncated": children_truncated,
    })
}

pub(crate) fn storage_tree_children_limit(query: &str) -> usize {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == "limit")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .map_or(STORAGE_TREE_CHILDREN_DEFAULT, |n| {
            n.clamp(1, STORAGE_TREE_CHILDREN_MAX)
        })
}

pub(crate) fn storage_tree_for_roots(
    artifacts_dir: &Path,
    rsi_dir: &Path,
    workspace_root: Option<&Path>,
    limit: usize,
    now_ms: i64,
) -> Value {
    let mut budget = TreeBudget {
        left: STORAGE_TREE_WALK_BUDGET,
    };
    let mut roots = vec![
        storage_tree_root("node-artifacts", artifacts_dir, limit, &mut budget),
        storage_tree_root("spawn-rsi", rsi_dir, limit, &mut budget),
    ];
    if let Some(ws) = workspace_root {
        roots.push(storage_tree_root("workspace", ws, limit, &mut budget));
    }
    json!({
        "canonical": "/api/storage/tree",
        "summary_endpoint": "/api/fleet",
        "summary_field": "health.storage",
        "generated_at_ms": now_ms,
        "walk_budget": STORAGE_TREE_WALK_BUDGET,
        "budget_exhausted": budget.left == 0,
        "roots": roots,
    })
}

/// `GET /api/storage/tree`: bounded per-directory byte/file tree for `node-artifacts`, `SPAWN_RSI_DIR`
/// and (when set) `SPAWN_WORKSPACE_ROOT`. Aggregate disk/DB growth stays on `/api/fleet` (`health.storage`).
pub(crate) fn storage_tree(query: &str) -> Value {
    let hm = crate::config::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let rsi = crate::env_value("SPAWN_RSI_DIR")
        .map_or_else(|| hm.join(".local/share/spawn-rsi"), PathBuf::from);
    let artifacts = crate::env_value("SPAWN_NODE_ARTIFACTS")
        .map_or_else(|| rsi.join("node-artifacts"), PathBuf::from);
    let ws = crate::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    storage_tree_for_roots(
        &artifacts,
        &rsi,
        ws.as_deref(),
        storage_tree_children_limit(query),
        now_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Bound, DAY_MS, Kept, READ_EVERY_MS, TESTS_TMPFS, days_left, growth_from, growth_of,
        kept_or_read, persistent_growth, tmpfs_build_targets_within, watched_host_paths,
    };
    use crate::storage::tests::{file, scratch};
    use serde_json::json;
    use std::sync::Mutex;

    #[test]
    fn attach_host_info_reports_free_bytes_without_root() {
        let out = super::attach_host_info(json!({"persistent_growth_bytes_per_day": 1024}), None);
        let free = out["free_bytes"]
            .as_u64()
            .expect("free_bytes falls back to / when root is None");
        assert_eq!(out["days_left"].as_u64(), Some(free / 1024));
    }

    #[test]
    fn storage_cache_growth_days_left_and_tmpfs_targets_matrix() {
        let kept: Mutex<Option<Kept>> = Mutex::new(None);
        let mut reads = Vec::new();
        let mut ask = |now: i64| {
            kept_or_read(&kept, now, |at| {
                reads.push(at);
                Ok(json!({"read_at_ms": at}))
            })
            .unwrap()
        };
        assert_eq!(ask(1_000)["read_at_ms"], 1_000);
        assert_eq!(ask(1_000 + READ_EVERY_MS - 1)["read_at_ms"], 1_000);
        assert_eq!(
            ask(1_000 + READ_EVERY_MS)["read_at_ms"],
            1_000 + READ_EVERY_MS
        );
        assert_eq!(reads.len(), 2);

        let oldest = json!({"at_ms": 0, "database": 100});
        assert_eq!(growth_of(200, &oldest, "database", DAY_MS), Some(100));
        assert!(growth_from(&oldest).is_some());
        assert_eq!(days_left(Some(1000), Some(100)), Some(10));
        assert_eq!(days_left(Some(1000), Some(0)), None);
        assert_eq!(days_left(Some(1000), None), None);
        assert_eq!(
            persistent_growth(
                &json!({"archive": 5, "projects": 3, "database": 10}),
                &["session_backups"]
            ),
            Some(18)
        );
        assert!(!TESTS_TMPFS.is_empty());
        assert!(!watched_host_paths().is_empty());

        let root = scratch("storage-matrix");
        for (name, bin, size) in [("target-a", "big.bin", 4096), ("target-b", "small.bin", 64)] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55\n",
            )
            .unwrap();
            file(&dir.join(bin), size);
        }
        let found = tmpfs_build_targets_within(
            &root,
            Bound {
                dirs: 1024,
                entries: 4096,
            },
        );
        let arr = found["targets"].as_array().unwrap();
        assert!(arr.len() >= 2);
        assert!(arr[0]["bytes"].as_u64() >= arr[1]["bytes"].as_u64());
        let _ = std::fs::remove_dir_all(&root);
    }
}
