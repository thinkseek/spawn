#![cfg(test)]
//! `spawn gc` on scratch trees: the shared fixtures, and the production
//! items the topic files reach through `super::`.

mod artifacts;
mod host;
mod host_guards;
mod host_walk;
mod options;
mod releases;

use std::fs::{self, OpenOptions};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use spawn_postgres::ActiveRemoteJobRefs;

use super::artifacts::sweep_artifacts;
use super::blobs::{
    ArtifactSweepCtx, RELEASE_GC_LOCK_FILE, acquire_release_gc_lock,
    confirm_still_expired_before_delete, prune_artifact_blobs,
};
use super::host::{
    GcDecision, GcKind, HostFacts, HostFlags, HostGcOutcome, HostPlan, Judged, MemoryPressure,
    Mounts, Procs, Protected, RamAbsence, RamRoot, Removal, SkipReason, Ttls, parse_locks,
    parse_sockets, sweep_host, walk_footprint,
};
use super::options::{GcScope, parse_args};
use super::releases::sweep_releases;
use super::report::ArtifactGcOutcome;
use super::trash::GC_TRASH_PREFIX;

static GC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    /// Creates the scratch tree atomically and exclusively at mode 0700 under
    /// a short root (`/tmp` when available, else `std::env::temp_dir()`).
    ///
    /// A long `TMPDIR` (the CI umask/SUN_LEN contract exercises a ~92-byte
    /// one) would push the sandbox socket under `tmp/spawn-sock/` past the
    /// 108-byte `sun_path` limit, so the label is intentionally omitted from
    /// the directory name. An existing entry (symlink included) on the
    /// predictable pid/seq name forces a fresh sequence instead of a
    /// `create_dir_all` reuse.
    fn new(_label: &str) -> Self {
        let root = if Path::new("/tmp").is_dir() {
            fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
        } else {
            std::env::temp_dir()
        };
        for _ in 0..32 {
            let seq = GC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("sp-gc-{}-{seq}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create gc temp dir {}: {error}", dir.display()),
            }
        }
        panic!(
            "could not allocate a unique gc temp dir under {}",
            root.display()
        )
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

/// A pid no process has: past Linux's `PID_MAX_LIMIT` (2^22) and macOS's
/// 99 999.
const NO_SUCH_PID: u32 = 4_194_305;

/// RAM scratch past its 60 minute TTL.
const RAM_OLD_SECS: u64 = 2 * 3_600;
/// Tmp scratch past its 24 hour TTL.
const TMP_OLD_SECS: u64 = 2 * 86_400;
/// A build directory past its 7 day TTL.
const TARGET_OLD_SECS: u64 = 8 * 86_400;

/// The host sweep's TTLs these tests judge by (the flags' defaults).
const TEST_TTLS: Ttls = Ttls {
    ram: Duration::from_hours(1),
    tmp: Duration::from_hours(24),
    target: Duration::from_hours(7 * 24),
};

/// A host sweep's sandbox: a RAM root, a tmp root and a worktree root of
/// its own, canonical, under one [`TempDir`]. A RAM root here is no tmpfs:
/// the plan is built as one, which `HostFlags::resolve` never would.
struct HostSandbox {
    _dir: TempDir,
    ram: PathBuf,
    tmp: PathBuf,
    wt: PathBuf,
}

impl HostSandbox {
    fn new(label: &str) -> Self {
        let dir = TempDir::new(&format!("host_{label}"));
        let root = |name: &str| {
            let path = dir.0.join(name);
            fs::create_dir_all(&path).expect("create sandbox root");
            fs::canonicalize(&path).expect("canonical sandbox root")
        };
        let (ram, tmp, wt) = (root("ram"), root("tmp"), root("wt"));
        Self {
            _dir: dir,
            ram,
            tmp,
            wt,
        }
    }

    /// The plan over the sandbox's roots, nothing protected.
    fn plan(&self) -> HostPlan {
        HostPlan {
            ram: RamRoot::Swept(self.ram.clone()),
            tmp_roots: vec![self.tmp.clone()],
            worktree_root: Some(self.wt.clone()),
            ttl: TEST_TTLS,
            protected: Protected::default(),
        }
    }
}

/// One host sweep at `now`, which must warn of nothing.
fn sweep_at(plan: &HostPlan, facts: &HostFacts, apply: bool, now: SystemTime) -> HostGcOutcome {
    let mut warnings = Vec::new();
    let outcome = sweep_host(plan, facts, apply, now, &mut warnings);
    assert!(warnings.is_empty(), "host sweep warned: {warnings:?}");
    outcome
}

/// One host sweep now.
fn sweep(plan: &HostPlan, facts: &HostFacts, apply: bool) -> HostGcOutcome {
    sweep_at(plan, facts, apply, SystemTime::now())
}

/// The decision the candidate at `path` got, if it was one.
fn decision_of(outcome: &HostGcOutcome, path: &Path) -> Option<GcDecision> {
    let shown = path.display().to_string();
    outcome
        .items
        .iter()
        .find(|item| item.path == shown)
        .map(|item| item.decision)
}

/// Writes `files` (relative to `root`, each `bytes` long) and dates every
/// entry from `root` down `age_secs` back.
fn aged_tree(root: &Path, files: &[&str], bytes: usize, age_secs: u64) {
    fs::create_dir_all(root).expect("create tree root");
    for file in files {
        write_file(&root.join(file), &vec![b'x'; bytes], None);
    }
    age_all(root, age_secs);
}

/// Dates `path` and everything under it `age_secs` back (a symlink is
/// never followed: it is left as it is).
fn age_all(path: &Path, age_secs: u64) {
    let meta = fs::symlink_metadata(path).expect("stat aged entry");
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).expect("read aged dir").flatten() {
            age_all(&entry.path(), age_secs);
        }
    }
    set_old_mtime(path, age_secs);
}
