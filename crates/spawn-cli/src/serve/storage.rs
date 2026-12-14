//! `/api/fleet`'s `health.storage` (docs/storage.md, "What uses the disk"):
//! what uses the disk, what the transcript archive grows by, how long the
//! disk lasts at that rate, and the fall of Claude Code's own transcripts.
//!
//! The free space of the workspace root's file system is read at each
//! request. The sizes (three walks and the database's figures) are read at
//! most every [`READ_EVERY_MS`] and kept between: the page polls
//! `/api/fleet` every 3 s in every tab, and a walk of the live root takes
//! about 0.3 s. `read_at_ms` says when they were read.
//!
//! `tmpfs_build_targets` lists the Cargo build directories (a directory
//! holding a CACHEDIR.TAG with the standard's signature) found under the
//! tmpfs (`SPAWN_ALERT_TMPFS_PATH`, else `/tmp`), at most
//! [`TMPFS_DEPTH`] levels down: there a build target holds RAM, not disk.
//! Read only; nothing there is ever removed from here. The look and the
//! measuring of what it finds read at most [`TMPFS_BOUND`] together. A test
//! run never looks at the host's tmpfs ([`tmpfs_root`], [`TESTS_TMPFS`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use crate::storage::{
    SharedCacheSizes, Sizes, WORKSPACE_BREAKDOWN_MAX_ENTRIES, WorkspaceBreakdown, archive,
    archive_path, is_cachedir_tagged, projects_path, shared_caches_with, walk, workspace_breakdown,
    workspaces,
};

/// How long the sizes are kept before they are read again.
pub(crate) const READ_EVERY_MS: i64 = 600_000;

const DAY_MS: i64 = 86_400_000;

/// The archive's growth is measured from the oldest sample of this window.
const GROWTH_WINDOW_MS: i64 = 7 * DAY_MS;

/// The archive's growth needs a sample at least this old.
const GROWTH_MIN_MS: i64 = DAY_MS;

/// `before` is the count of the newest sample at least this old.
const BEFORE_MS: i64 = 3_600_000;

/// How deep under the tmpfs a build directory is looked for: `/tmp/<a>`,
/// `/tmp/<a>/<b>` (`/tmp/x/target`), `/tmp/<a>/<b>/<c>`.
pub(crate) const TMPFS_DEPTH: usize = 3;

/// How many directories the look for build directories and the measuring
/// of those it finds read at most, together: a /tmp of many folders, or a
/// build directory of many, is read in part, and says so (`partial`).
pub(crate) const TMPFS_DIRS_MAX: usize = 4096;

/// How many directory entries the look and the measuring take at most,
/// together: a build directory of many files is measured in part, and says
/// so (`partial`).
pub(crate) const TMPFS_ENTRIES_MAX: usize = 100_000;

/// The tmpfs a test run looks under instead of the host's: a path that is
/// not there, so no test reads the host's `/tmp` (or
/// `SPAWN_ALERT_TMPFS_PATH`) through [`report`]; a test that wants build
/// directories passes a sandbox of its own to [`tmpfs_build_targets`].
#[cfg(test)]
pub(crate) const TESTS_TMPFS: &str = "/nonexistent/spawn-tests-tmpfs";

/// The host's tmpfs: `SPAWN_ALERT_TMPFS_PATH` (the tmpfs alert's), else
/// `/tmp`.
fn host_tmpfs_root() -> PathBuf {
    crate::env_value("SPAWN_ALERT_TMPFS_PATH").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// The tmpfs looked under: the host's ([`host_tmpfs_root`]); in a test run
/// [`TESTS_TMPFS`], whichever test reaches [`report`] (the serve and Core
/// lines readings, the alerts monitor's guardrails).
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

/// The host paths no test may walk: `/tmp` and the host's tmpfs
/// ([`host_tmpfs_root`]).
#[cfg(test)]
pub(crate) fn watched_host_paths() -> Vec<PathBuf> {
    vec![PathBuf::from("/tmp"), host_tmpfs_root()]
}

/// In a test run, a look under `root` that would read a watched host path
/// ([`watched_host_paths`]: `root` is one, or holds one) stops the test
/// before anything is read.
#[cfg(test)]
fn refuse_a_watched_host_path(root: &Path) {
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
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

/// What the look for build directories may read: directories and entries,
/// for the look and the measuring together.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bound {
    pub(crate) dirs: usize,
    pub(crate) entries: usize,
}

/// The bound the live look reads within.
pub(crate) const TMPFS_BOUND: Bound = Bound {
    dirs: TMPFS_DIRS_MAX,
    entries: TMPFS_ENTRIES_MAX,
};

/// What is left of a [`Bound`]; `spent` once anything was left unread for
/// it.
struct Budget {
    left: Bound,
    spent: bool,
}

impl Budget {
    /// Take one directory read; false (and spent) when none is left.
    fn dir(&mut self) -> bool {
        Self::take(&mut self.left.dirs, &mut self.spent)
    }

    /// Take one entry; false (and spent) when none is left.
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

/// The regular files under the build directory `dir`, no symlink followed,
/// within `budget`: their sizes, and whether all of it was read.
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

/// The Cargo build directories under `root` (the tmpfs), read only:
/// `{root, bytes, files, partial, targets: [{path, bytes, files, partial}]}`,
/// the targets largest first. A tagged directory is not entered further; no
/// symlink is followed; at most [`TMPFS_DEPTH`] levels are looked through,
/// and the look and the measuring together read at most [`TMPFS_BOUND`]
/// (`partial` when anything was left unread; a target's own `partial` when
/// it was measured in part). A `root` that cannot be read has no targets.
pub(crate) fn tmpfs_build_targets(root: &Path) -> Value {
    tmpfs_build_targets_within(root, TMPFS_BOUND)
}

/// [`tmpfs_build_targets`] within `bound`.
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
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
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
    found.sort_by(|(a_path, a, _), (b_path, b, _)| b.bytes.cmp(&a.bytes).then(a_path.cmp(b_path)));
    let bytes = found
        .iter()
        .fold(0_u64, |sum, (_, sizes, _)| sum.saturating_add(sizes.bytes));
    let files = found
        .iter()
        .fold(0_u64, |sum, (_, sizes, _)| sum.saturating_add(sizes.files));
    json!({
        "root": root.display().to_string(),
        "bytes": bytes,
        "files": files,
        "partial": budget.spent,
        "targets": found
            .iter()
            .map(|(path, sizes, partial)| json!({
                "path": path.display().to_string(),
                "bytes": sizes.bytes,
                "files": sizes.files,
                "partial": partial,
            }))
            .collect::<Vec<_>>(),
    })
}

/// The sizes of the last read, and when.
pub(crate) struct Kept {
    read_at_ms: i64,
    sizes: Value,
}

/// The sizes, read at most every [`READ_EVERY_MS`] and kept between.
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// The kept sizes when they are younger than [`READ_EVERY_MS`] at
/// `now_ms`; else those `read` gives at `now_ms`, kept. The lock is held
/// through a read, so requests at once walk the disk once.
pub(crate) fn kept_or_read(
    kept: &Mutex<Option<Kept>>,
    now_ms: i64,
    read: impl FnOnce(i64) -> Result<Value, String>,
) -> Result<Value, String> {
    let mut kept = kept
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sizes) = kept
        .as_ref()
        .filter(|kept| (0..READ_EVERY_MS).contains(&now_ms.saturating_sub(kept.read_at_ms)))
    {
        return Ok(sizes.sizes.clone());
    }
    let sizes = read(now_ms)?;
    *kept = Some(Kept {
        read_at_ms: now_ms,
        sizes: sizes.clone(),
    });
    Ok(sizes)
}

/// What the walks found.
pub(crate) struct Walked {
    pub(crate) root: Option<PathBuf>,
    pub(crate) archive: Sizes,
    pub(crate) workspaces: Sizes,
    pub(crate) projects_path: PathBuf,
    pub(crate) projects: Sizes,
    /// The session backups' `estimated_bytes` (objective 097); `None`
    /// without a status file that reads with that number.
    pub(crate) session_backups: Option<u64>,
    /// The Cargo build directories on the tmpfs
    /// ([`tmpfs_build_targets`]).
    pub(crate) tmpfs_build_targets: Value,
    /// Bounded per-workspace disk usage classification (`repo` / `.git` / rebuild caches).
    pub(crate) workspace_breakdown: Option<WorkspaceBreakdown>,
    /// Active or residual shared host build cache usage (`#105`).
    pub(crate) shared_build_cache: Option<SharedCacheSizes>,
}

impl Walked {
    /// Walk the archive and the workspaces of `root` (when there is one)
    /// and Claude Code's projects directory, and look for build directories
    /// on the tmpfs at `tmpfs_root` (the live callers pass [`tmpfs_root`];
    /// the tests a sandbox of their own, never the host's `/tmp`).
    pub(crate) fn read(root: Option<&Path>, projects_path: PathBuf, tmpfs_root: &Path) -> Self {
        Self::read_with_env(root, projects_path, tmpfs_root, &crate::env_value)
    }

    /// [`Walked::read`] using caller-supplied `lookup` for shared build cache resolution.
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

/// The bytes a grower gains per day (objective 065 for the archive, 085
/// for every grower that persists): its `bytes` now less the `field` of
/// `oldest` (the oldest sample of the last 7 days that carries it), over
/// the days between them, rounded down. `None` without such a sample at
/// least a day old.
pub(crate) fn growth_of(bytes: u64, oldest: &Value, field: &str, read_at_ms: i64) -> Option<i64> {
    let at = oldest["at_ms"].as_i64()?;
    let then = oldest[field].as_i64()?;
    let elapsed = read_at_ms.saturating_sub(at);
    if elapsed < GROWTH_MIN_MS {
        return None;
    }
    let appended = i128::from(bytes) - i128::from(then);
    i64::try_from((appended * i128::from(DAY_MS)).div_euclid(i128::from(elapsed))).ok()
}

/// The growth of every grower that persists (objective 085), in bytes a
/// day: the archive's (`archive_bytes`, without a root none), Claude Code's
/// transcripts' (`projects_bytes`) and the database's (`database_bytes`,
/// against `database`, this answer's database bytes), each from the oldest
/// sample of the window that carries it (`carrying`, as
/// `PostgresStore::host_storage` reads it).
pub(crate) fn growth_parts(
    archive: Option<u64>,
    projects: u64,
    database: Option<u64>,
    carrying: &Value,
    read_at_ms: i64,
) -> Value {
    let part = |bytes: Option<u64>, field: &str| {
        bytes.and_then(|bytes| growth_of(bytes, &carrying[field], field, read_at_ms))
    };
    json!({
        "archive": part(archive, "archive_bytes"),
        "projects": part(Some(projects), "projects_bytes"),
        "database": part(database, "database_bytes"),
    })
}

/// The persistent growth's parts, each by the sample field it is measured
/// from: the three of objective 085 and the session backups' (097).
const PARTS: [(&str, &str); 4] = [
    ("archive", "archive_bytes"),
    ("projects", "projects_bytes"),
    ("database", "database_bytes"),
    ("session_backups", "session_backup_bytes"),
];

/// The session backups' growth (objective 097), measured as the other
/// parts are ([`growth_of`]): `bytes` (this answer's `estimated_bytes`, the
/// status file's) less the oldest sample of the window carrying
/// `session_backup_bytes`, over the days between. Null without `bytes` or
/// such a sample a day old.
pub(crate) fn session_backups_part(bytes: Option<u64>, carrying: &Value, read_at_ms: i64) -> Value {
    json!(bytes.and_then(|bytes| growth_of(
        bytes,
        &carrying["session_backup_bytes"],
        "session_backup_bytes",
        read_at_ms
    )))
}

/// The parts left out of the sum because their source cannot be read now
/// (objective 097): the session backups' while no status file reads, or
/// the one that reads holds no `estimated_bytes` number (`session_backups`
/// is that number). A format change excludes the part; it never nulls the
/// whole forecast.
pub(crate) fn growth_excluded(session_backups: Option<u64>) -> Vec<&'static str> {
    if session_backups.is_some() {
        Vec::new()
    } else {
        vec!["session_backups"]
    }
}

/// The counted parts' sum ([`growth_parts`], [`session_backups_part`]),
/// those `excluded` left out; `None` while any counted part is.
pub(crate) fn persistent_growth(parts: &Value, excluded: &[&str]) -> Option<i64> {
    PARTS
        .iter()
        .filter(|(part, _)| !excluded.contains(part))
        .try_fold(0_i64, |sum, (part, _)| {
            sum.checked_add(parts[*part].as_i64()?)
        })
}

/// The moment the archive's growth is first measured (objective 083): the
/// `at_ms` of `oldest` (the oldest sample of the last 7 days carrying the
/// archive's size, the one its growth is measured from, [`growth_parts`])
/// plus [`GROWTH_MIN_MS`]. `None` without a sample.
pub(crate) fn growth_from(oldest: &Value) -> Option<i64> {
    oldest["at_ms"].as_i64()?.checked_add(GROWTH_MIN_MS)
}

/// When each part of the growth is first measured (objective 098): for
/// every part of [`growth_parts`] (and [`session_backups_part`]), the
/// oldest sample of the window carrying its field plus a day
/// ([`growth_from`], 083's rule per part), from `carrying` as
/// [`growth_parts`] reads it; null without such a sample. The archive's is
/// also null without a workspace root (`rooted` false), as 083's
/// `growth_from_ms`, which it equals.
pub(crate) fn growth_from_parts(carrying: &Value, rooted: bool) -> Value {
    Value::Object(
        PARTS
            .iter()
            .map(|(part, field)| {
                let from = if *part == "archive" && !rooted {
                    None
                } else {
                    growth_from(&carrying[*field])
                };
                ((*part).to_string(), json!(from))
            })
            .collect(),
    )
}

/// The moment the persistent growth is first measured (objective 091): the
/// latest of its counted parts' moments ([`growth_from`] of the oldest
/// sample of the window carrying each part's size, `carrying` as
/// [`growth_parts`] reads it), those `excluded` left out. `None` while any
/// counted part has no such sample.
pub(crate) fn persistent_from(carrying: &Value, excluded: &[&str]) -> Option<i64> {
    PARTS
        .iter()
        .filter(|(part, _)| !excluded.contains(part))
        .try_fold(i64::MIN, |latest, (_, field)| {
            Some(latest.max(growth_from(&carrying[*field])?))
        })
}

/// How many days `free` bytes last at `growth` bytes a day, rounded down;
/// `None` when either is unknown or what persists does not grow.
pub(crate) fn days_left(free: Option<u64>, growth: Option<i64>) -> Option<u64> {
    let growth = u64::try_from(growth?).ok().filter(|growth| *growth > 0)?;
    Some(free? / growth)
}

/// The test databases' entries (objective 074): `{role, name, bytes,
/// schemas}` for each `(role, reading)`, in the order given (the gates'
/// first); one that could not be read has its name, bytes and schemas
/// null, and says why (`error`).
pub(crate) fn test_databases(readings: Vec<(&'static str, Result<Value, String>)>) -> Value {
    readings
        .into_iter()
        .map(|(role, reading)| match reading {
            Ok(reading) => json!({
                "role": role, "name": reading["name"], "bytes": reading["bytes"],
                "schemas": reading["schemas"],
            }),
            Err(error) => json!({
                "role": role, "name": null, "bytes": null, "schemas": null,
                "error": crate::alerts::scrub(&error),
            }),
        })
        .collect()
}

fn workspace_breakdown_json(breakdown: &WorkspaceBreakdown) -> Value {
    json!({
        "workspace_count": breakdown.workspace_count,
        "total_bytes": breakdown.total_bytes,
        "repo_bytes": breakdown.repo_bytes,
        "git_bytes": breakdown.git_bytes,
        "build_cache_bytes": breakdown.build_cache_bytes,
        "files": breakdown.files,
        "truncated": breakdown.truncated,
        "workspaces": breakdown
            .workspaces
            .iter()
            .map(|ws| json!({
                "name": ws.name,
                "total_bytes": ws.total_bytes,
                "repo_bytes": ws.repo_bytes,
                "git_bytes": ws.git_bytes,
                "build_cache_bytes": ws.build_cache_bytes,
                "files": ws.files,
                "truncated": ws.truncated,
            }))
            .collect::<Vec<_>>(),
    })
}

fn shared_build_cache_json(cache: &SharedCacheSizes) -> Value {
    json!({
        "path": cache.path.display().to_string(),
        "bytes": cache.sizes.bytes,
        "files": cache.sizes.files,
        "enabled": cache.enabled,
    })
}

/// The kept part of the figures, read at `read_at_ms`: the sizes, the
/// database's, the test databases' ([`test_databases`]), the archive's
/// growth, the growth of every grower that persists ([`growth_parts`]) and
/// their sum, and Claude Code's count before, from `samples` (`{carrying,
/// before}`, as `PostgresStore::host_storage` reads them for this moment).
pub(crate) fn sizes(
    read_at_ms: i64,
    walked: &Walked,
    samples: &Value,
    database: &Value,
    tests: &Value,
) -> Value {
    let path = |path: &Path| path.display().to_string();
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
        "archive": root.map(|root| json!({
            "path": path(&archive_path(root)),
            "bytes": walked.archive.bytes,
            "files": walked.archive.files,
        })),
        "projects": {
            "path": path(&walked.projects_path),
            "bytes": walked.projects.bytes,
            "files": walked.projects.files,
            "before": samples["before"]["projects_files"].as_u64(),
        },
        "workspaces": root.map(|root| json!({
            "path": path(root),
            "bytes": walked.workspaces.bytes,
        })),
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

/// The figures with the free space now: `free_bytes` and `days_left` (at
/// the persistent growth, objective 085).
pub(crate) fn with_free(mut sizes: Value, free: Option<u64>) -> Value {
    let days = days_left(free, sizes["persistent_growth_bytes_per_day"].as_i64());
    sizes["free_bytes"] = json!(free);
    sizes["days_left"] = json!(days);
    sizes
}

fn attach_host_info(sizes: Value, root: Option<&Path>) -> Value {
    let free = root.and_then(|root| crate::disk::free_bytes(root).ok());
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
        .map_err(|error| error.to_string())?;
    let database = store.database_size().map_err(|error| error.to_string())?;
    Ok(sizes(read_at_ms, walked, &samples, &database, tests))
}

fn compute_storage_outside_pool(read_at_ms: i64, root: Option<&Path>) -> Result<Value, String> {
    let walked = Walked::read(root, projects_path(), &tmpfs_root());
    // The gates' test database and the engines', each when its URL is
    // set (objective 074), read outside the reader pool slot.
    let passfile = crate::config::pg_passfile();
    let tests = test_databases(
        crate::alerts::test_database_urls()
            .into_iter()
            .map(|(role, url)| {
                (
                    role,
                    spawn_postgres::test_database_size_with_passfile(&url.0, passfile.as_deref())
                        .map_err(|error| error.to_string()),
                )
            })
            .collect(),
    );
    let store = super::open_store()?;
    read_storage_with_walked(&store, read_at_ms, &walked, &tests)
}

static STORAGE_REFRESHING: AtomicBool = AtomicBool::new(false);
static COLD_FLIGHT: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

struct ResetAtomic<'a>(&'a AtomicBool);
impl Drop for ResetAtomic<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ResetColdFlight<'a>(&'a Mutex<bool>, &'a Condvar);
impl Drop for ResetColdFlight<'_> {
    fn drop(&mut self) {
        let mut active = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = false;
        self.1.notify_all();
    }
}

/// Non-blocking `/api/fleet` storage read: serves cached sizes when fresh,
/// returns stale sizes with a single background refresh thread outside any DB
/// pool slot when expired, and singleflights cold misses without holding a DB
/// pool slot across the filesystem walk.
pub(crate) fn report_for_fleet(now_ms: i64) -> Result<Value, String> {
    let root = crate::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let stale = {
        let kept = KEPT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match kept.as_ref() {
            Some(entry)
                if (0..READ_EVERY_MS).contains(&now_ms.saturating_sub(entry.read_at_ms)) =>
            {
                return Ok(attach_host_info(entry.sizes.clone(), root.as_deref()));
            }
            Some(entry) if !cfg!(test) => Some(entry.sizes.clone()),
            _ => None,
        }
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
                        let mut kept = KEPT
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *kept = Some(Kept {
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

    // Cold miss: singleflight outside DB pool slots.
    let (flight_lock, flight_cond) = &COLD_FLIGHT;
    {
        let mut active = flight_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active {
            active = flight_cond
                .wait(active)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = KEPT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .filter(|k| (0..READ_EVERY_MS).contains(&now_ms.saturating_sub(k.read_at_ms)))
            {
                return Ok(attach_host_info(entry.sizes.clone(), root.as_deref()));
            }
        }
        *active = true;
    }
    let _cold_guard = ResetColdFlight(flight_lock, flight_cond);
    let fresh = compute_storage_outside_pool(now_ms, root.as_deref())?;
    {
        let mut kept = KEPT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *kept = Some(Kept {
            read_at_ms: now_ms,
            sizes: fresh.clone(),
        });
    }
    Ok(attach_host_info(fresh, root.as_deref()))
}

/// `health.storage` now: the free space of the workspace root
/// (`SPAWN_WORKSPACE_ROOT`) and this host's storage tiers (`ram`, `disks`,
/// `placement`: [`crate::disk::Tiers`], as `spawn storage disks --json`
/// prints them) read now, the sizes kept or read.
pub(crate) fn report(store: &PostgresStore, now_ms: i64) -> Result<Value, String> {
    let root = crate::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let sizes = kept_or_read(&KEPT, now_ms, |read_at_ms| {
        let walked = Walked::read(root.as_deref(), projects_path(), &tmpfs_root());
        let passfile = crate::config::pg_passfile();
        let tests = test_databases(
            crate::alerts::test_database_urls()
                .into_iter()
                .map(|(role, url)| {
                    (
                        role,
                        spawn_postgres::test_database_size_with_passfile(
                            &url.0,
                            passfile.as_deref(),
                        )
                        .map_err(|error| error.to_string()),
                    )
                })
                .collect(),
        );
        read_storage_with_walked(store, read_at_ms, &walked, &tests)
    })?;
    Ok(attach_host_info(sizes, root.as_deref()))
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
        let a = root.join("target-a");
        let b = root.join("target-b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(
            a.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        file(&a.join("big.bin"), 4096);
        std::fs::write(
            b.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        file(&b.join("small.bin"), 64);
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
