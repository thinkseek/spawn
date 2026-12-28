//! The store: layout, objects, access records and pins.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::digest::{Digest, Verified, is_lower_hex, verify_reader};
use crate::gc::read_dir_or_empty;
use crate::{Algo, CasError};

/// The file that marks a directory as a store.
pub const CAS_MARKER: &str = ".spawn-cas";
/// Outer lock at `<cas_root>/refs.journal.lock` serializing ref commits, journal appends, and GC.
pub const REFS_JOURNAL_LOCK: &str = "refs.journal.lock";

const MARKER_TEXT: &str = "spawn-cas v1\n";
const LAYOUT: [&str; 5] = ["objects", "chunk-index", "pins", "access", "tmp"];
const GC_LOCK: &str = ".lock";
const OBJECT_REPAIR_LOCK: &str = ".repair.lock";

/// The clock of access records and temporary-file ages.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The system clock.
pub fn system_clock() -> Clock {
    Arc::new(SystemTime::now)
}

/// In-process broadcast that a new object has just been published.
///
/// Leased gate jobs can be authorized before every closure leaf is materialized
/// locally: a concurrent fetch/publish lands an object while the job's sandbox
/// populate is already opening it. Readers that hit a not-yet-present object
/// wait on this signal instead of racing the fetch and failing with ENOENT.
/// The signal is best-effort wake-up; callers always re-check the store after
/// waking and bound the wait, so a missed notification cannot hang a read.
#[derive(Default)]
pub(crate) struct PublishSignal {
    version: Mutex<u64>,
    wake: Condvar,
}

impl PublishSignal {
    fn notify_published(&self) {
        let mut version = self
            .version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *version = version.saturating_add(1);
        self.wake.notify_all();
    }

    fn current_version(&self) -> u64 {
        *self
            .version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Block until the version advances past `seen` or `timeout` elapses.
    /// Returns the version observed on wake/timeout.
    fn wait_advance(&self, seen: u64, timeout: Duration) -> u64 {
        let mut version = self
            .version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + timeout;
        while *version <= seen {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = self
                .wake
                .wait_timeout(version, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            version = guard;
        }
        *version
    }
}

/// Whether `name` matches `[A-Za-z0-9_][A-Za-z0-9._:-]{0,127}`.
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= 128
        && bytes.split_first().is_some_and(|(first, rest)| {
            (first.is_ascii_alphanumeric() || *first == b'_')
                && rest
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(b))
        })
}

pub(crate) fn check_name(what: &'static str, name: &str) -> Result<(), CasError> {
    is_valid_name(name)
        .then_some(())
        .ok_or_else(|| CasError::BadName {
            what,
            name: name.to_string(),
        })
}

pub(crate) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

pub(crate) fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

pub(crate) fn open_plain_with(path: &Path, opts: &fs::OpenOptions) -> Result<fs::File, CasError> {
    let file = opts.open(path).map_err(|e| {
        if e.raw_os_error() == Some(libc::ELOOP) {
            CasError::NotPlain(path.to_path_buf())
        } else {
            e.into()
        }
    })?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(CasError::NotPlain(path.to_path_buf()))
    }
}

pub(crate) fn open_plain_file(path: &Path) -> Result<fs::File, CasError> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    open_plain_with(path, &opts)
}

fn create_new(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn open_exclusive_lock(path: &Path) -> Result<fs::File, CasError> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = open_plain_with(path, &opts)?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn sync_parent_dir(path: &Path) -> Result<(), CasError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        open_nofollow(parent)?.sync_all()?;
    }
    Ok(())
}

pub(crate) fn plain_dir(path: &Path) -> Result<(), CasError> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(CasError::NotPlain(path.to_path_buf()))
    }
}

/// What [`Store::publish`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publish {
    /// The object was named from the staged file.
    Created,
    /// An object of that digest was already there; it was kept.
    Exists,
}

/// An object found under `objects/` ([`Store::objects`]).
#[derive(Debug, Clone)]
pub struct ObjectEntry {
    /// Its address.
    pub digest: Digest,
    /// Where it is.
    pub path: PathBuf,
    /// Its metadata (not following links: it is a regular file).
    pub meta: fs::Metadata,
}

/// Exclusive pin/GC lock ([`Store::lock_gc`]), released on drop.
#[derive(Debug)]
pub struct GcLock {
    _file: fs::File,
}

/// Shared pin/GC lock ([`Store::lock_gc_shared`]), released on drop.
#[derive(Debug)]
pub struct GcSharedLock {
    _file: fs::File,
}

/// Exclusive refs-journal lock ([`Store::lock_refs_journal`]), released on drop.
#[derive(Debug)]
pub struct RefsJournalLock {
    _file: fs::File,
}

/// Exclusive object-repair lock ([`Store::lock_object_repair`]), released on drop.
#[derive(Debug)]
pub struct ObjectRepairLock {
    _file: fs::File,
}

pub(crate) fn remove_damaged_if_same_inode(path: &Path, opened: (u64, u64)) -> io::Result<bool> {
    let current = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if (current.dev(), current.ino()) != opened {
        return Ok(false);
    }
    remove_missing_ok(path)
}

/// What a verified read does with an object whose bytes do not hash to its address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDamage {
    /// Remove the object so the next use is a miss.
    Remove,
    /// Leave the store untouched.
    Keep,
}

/// How CAS object/index writes establish crash durability before returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteBarrier {
    /// Fsync the staged file and parent shard directory before returning.
    Immediate,
    /// Defer `sync_all()` until [`Store::sync_store`] runs.
    DeferredToSyncStore,
}

#[cfg(not(target_os = "linux"))]
const PENDING_SYNC_CAP: usize = 2_048;

#[cfg(not(target_os = "linux"))]
#[derive(Default)]
struct PendingSyncs {
    objects: Vec<PathBuf>,
    dirs: BTreeSet<PathBuf>,
}

/// One spawn-cas root.
pub struct Store {
    root: PathBuf,
    clock: Clock,
    created_shards: Box<[AtomicBool; 256]>,
    pins_dir_ready: AtomicBool,
    publish: PublishSignal,
    #[cfg(not(target_os = "linux"))]
    pending_syncs: std::sync::Mutex<PendingSyncs>,
}

fn shard_slot(digest: &Digest) -> Option<usize> {
    (digest.algo() == Algo::Sha256)
        .then(|| u8::from_str_radix(digest.shard(), 16).ok())
        .flatten()
        .map(usize::from)
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

pub(crate) fn scan_sharded_files(
    base_dir: &Path,
    algo: Algo,
    reject_non_plain: bool,
) -> Result<Vec<ObjectEntry>, CasError> {
    let mut found = Vec::new();
    for shard in read_dir_or_empty(&base_dir.join(algo.name()))? {
        let shard_name = shard.file_name().to_string_lossy().into_owned();
        if !is_shard(&shard_name) || !shard.file_type()?.is_dir() {
            continue;
        }
        for entry in read_dir_or_empty(&shard.path())? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !crate::is_hex64(&name) || !name.starts_with(&shard_name) {
                continue;
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if !meta.is_file() {
                if reject_non_plain {
                    return Err(CasError::NotPlain(path));
                }
                continue;
            }
            found.push(ObjectEntry {
                digest: Digest::from_parts(algo, &name)?,
                path,
                meta,
            });
        }
    }
    found.sort_by(|l, r| l.digest.cmp(&r.digest));
    Ok(found)
}

fn read_file_bounded(
    file: &mut fs::File,
    max_len: Option<u64>,
    kind: &'static str,
) -> Result<(Vec<u8>, (u64, u64)), CasError> {
    let meta = file.metadata()?;
    let opened = (meta.dev(), meta.ino());
    let too_large = |actual: u64, cap: u64| CasError::TooLarge {
        kind,
        size: usize::try_from(actual).unwrap_or(usize::MAX),
        max: usize::try_from(cap).unwrap_or(usize::MAX),
    };
    if let Some(cap) = max_len
        && meta.len() > cap
    {
        return Err(too_large(meta.len(), cap));
    }
    let hint = max_len.map_or(meta.len(), |cap| meta.len().min(cap));
    let mut bytes = Vec::with_capacity(usize::try_from(hint).unwrap_or(0).min(16 << 20));
    if let Some(cap) = max_len {
        io::Read::by_ref(file)
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)?;
        let got = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if got > cap {
            return Err(too_large(got, cap));
        }
    } else {
        file.read_to_end(&mut bytes)?;
    }
    Ok((bytes, opened))
}

impl Store {
    /// Open or initialize the CAS root at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, CasError> {
        let root = root.into();
        claim(&root)?;
        for dir in LAYOUT {
            plain_dir(&root.join(dir))?;
        }
        Ok(Self {
            root,
            clock: system_clock(),
            created_shards: Box::new(std::array::from_fn(|_| AtomicBool::new(false))),
            pins_dir_ready: AtomicBool::new(true),
            publish: PublishSignal::default(),
            #[cfg(not(target_os = "linux"))]
            pending_syncs: std::sync::Mutex::new(PendingSyncs::default()),
        })
    }

    /// Replace the store's clock (used in tests).
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Current publication counter. Every object newly stored via
    /// [`Store::put`]/[`Store::commit`],
    /// [`Store::put_or_repair_hashed_bytes_with_barrier`], or [`Store::publish`]
    /// advances it and wakes waiters.
    pub fn publish_version(&self) -> u64 {
        self.publish.current_version()
    }

    /// Block until the publication counter advances past `seen_version` or
    /// `timeout` elapses, returning the counter value observed. Callers must
    /// re-check the object after waking: notifications are global and may be
    /// spurious or for unrelated objects.
    pub fn wait_for_publish(&self, seen_version: u64, timeout: Duration) -> u64 {
        self.publish.wait_advance(seen_version, timeout)
    }

    /// Current time according to the store's clock.
    pub fn now(&self) -> SystemTime {
        (self.clock)()
    }

    /// `tmp/`: staging directory for writes.
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn sharded_path(&self, kind: &str, digest: &Digest) -> PathBuf {
        self.root
            .join(kind)
            .join(digest.algo().name())
            .join(digest.shard())
            .join(digest.hex())
    }

    /// Path to object `digest` under `objects/`.
    pub fn object_path(&self, digest: &Digest) -> PathBuf {
        self.sharded_path("objects", digest)
    }

    /// Path to chunk index for `file_digest` under `chunk-index/`.
    pub fn chunk_index_path(&self, file_digest: &Digest) -> PathBuf {
        self.sharded_path("chunk-index", file_digest)
    }

    /// Path to the access record of `digest` in `namespace`.
    pub fn access_path(&self, namespace: &str, digest: &Digest) -> PathBuf {
        self.root
            .join("access")
            .join(namespace)
            .join(digest.algo().name())
            .join(digest.hex())
    }

    /// Whether the object exists as a regular file.
    pub fn has(&self, digest: &Digest) -> bool {
        fs::symlink_metadata(self.object_path(digest)).is_ok_and(|m| m.is_file())
    }

    /// Whether the blob is present as a single object or chunk index.
    pub fn has_blob(&self, digest: &Digest) -> bool {
        self.has(digest)
            || fs::symlink_metadata(self.chunk_index_path(digest)).is_ok_and(|m| m.is_file())
    }

    #[cfg(not(target_os = "linux"))]
    fn record_deferred_sync(&self, target: &Path) -> Result<(), CasError> {
        let overflow = {
            let mut guard = self
                .pending_syncs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.objects.push(target.to_path_buf());
            if let Some(parent) = target.parent() {
                guard.dirs.insert(parent.to_path_buf());
            }
            (guard.objects.len() >= PENDING_SYNC_CAP || guard.dirs.len() >= 256)
                .then(|| std::mem::take(&mut *guard))
        };
        if let Some(batch) = overflow {
            Self::flush_sync_batch(batch)?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn flush_sync_batch(batch: PendingSyncs) -> Result<(), CasError> {
        for path in batch.objects.into_iter().chain(batch.dirs) {
            match open_nofollow(&path) {
                Ok(f) => f.sync_all()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Flush buffered object and index writes in this store's filesystem.
    pub fn sync_store(&self) -> Result<(), CasError> {
        #[cfg(not(target_os = "linux"))]
        {
            let batch = std::mem::take(
                &mut *self
                    .pending_syncs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            Self::flush_sync_batch(batch)?;
        }
        let dir = open_nofollow(&self.root)?;
        #[cfg(target_os = "linux")]
        rustix::fs::syncfs(&dir).map_err(io::Error::from)?;
        #[cfg(not(target_os = "linux"))]
        dir.sync_all()?;
        Ok(())
    }

    /// Open `digest`'s object file (`O_NOFOLLOW | O_NONBLOCK`, regular file only).
    pub fn open_object(&self, digest: &Digest) -> Result<fs::File, CasError> {
        open_plain_file(&self.object_path(digest))
    }

    /// Re-hash the stored object without removing anything on mismatch.
    pub fn verify(&self, digest: &Digest) -> Result<(), CasError> {
        verify_reader(&mut self.open_object(digest)?, digest).map(drop)
    }

    pub(crate) fn verify_and_open_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<fs::File, CasError> {
        let path = self.object_path(digest);
        let mut file = open_plain_file(&path)?;
        let meta = file.metadata()?;
        if let Err(error) = verify_reader(&mut file, digest) {
            if error.is_mismatch() && on_damage == OnDamage::Remove {
                let _repair_lock = self.lock_object_repair()?;
                remove_damaged_if_same_inode(&path, (meta.dev(), meta.ino()))?;
            }
            drop(file);
            return Err(error);
        }
        file.seek(io::SeekFrom::Start(0))?;
        Ok(file)
    }

    /// Read and verify the object's bytes, removing it on hash mismatch.
    pub fn read(&self, digest: &Digest) -> Result<Vec<u8>, CasError> {
        self.read_verified(digest, OnDamage::Remove, None)
    }

    /// Read and verify the object's bytes with configurable damage policy.
    pub fn read_with(&self, digest: &Digest, on_damage: OnDamage) -> Result<Vec<u8>, CasError> {
        self.read_verified(digest, on_damage, None)
    }

    /// Like [`Store::read_with`], capping materialized bytes at `max_len`.
    pub fn read_with_bounded(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
        max_len: u64,
    ) -> Result<Vec<u8>, CasError> {
        self.read_verified(digest, on_damage, Some(max_len))
    }

    fn read_verified(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
        max_len: Option<u64>,
    ) -> Result<Vec<u8>, CasError> {
        let path = self.object_path(digest);
        let mut file = open_plain_file(&path)?;
        let (bytes, opened) = read_file_bounded(&mut file, max_len, "CAS object")?;
        let result = match crate::digest::verify_bytes(&bytes, digest) {
            Ok(_) => Ok(bytes),
            Err(error) => {
                if error.is_mismatch() && on_damage == OnDamage::Remove {
                    let _repair_lock = self.lock_object_repair()?;
                    remove_damaged_if_same_inode(&path, opened)?;
                }
                Err(error)
            }
        };
        drop(file);
        result
    }

    /// Record a use of `digest` in `namespace` using the store's clock.
    pub fn touch(&self, namespace: &str, digest: &Digest) -> Result<(), CasError> {
        check_name("namespace", namespace)?;
        let path = self.access_path(namespace, digest);
        let open = || {
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
        };
        let file = match open() {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let ns_dir = self.root.join("access").join(namespace);
                plain_dir(&ns_dir)?;
                plain_dir(&ns_dir.join(digest.algo().name()))?;
                open()?
            }
            Err(e) => return Err(e.into()),
        };
        let now = self.now();
        file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))?;
        Ok(())
    }

    /// Create a new empty file in `tmp/` named `<prefix>-<pid>-<n>` (mode `0600`).
    pub fn temp_file(&self, prefix: &str) -> Result<(fs::File, PathBuf), CasError> {
        loop {
            let path = self.tmp_dir().join(format!("{prefix}-{}", unique_suffix()));
            match create_new(&path) {
                Ok(file) => return Ok((file, path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(crate) fn stage_temp_file(
        &self,
        prefix: &str,
        bytes: &[u8],
        mode: u32,
        sync: bool,
        set_mtime: bool,
    ) -> Result<PathBuf, CasError> {
        let (mut file, staged) = self.temp_file(prefix)?;
        let now = self.now();
        let res = file
            .write_all(bytes)
            .and_then(|()| file.flush())
            .and_then(|()| if sync { file.sync_all() } else { Ok(()) })
            .and_then(|()| {
                if set_mtime {
                    file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))
                } else {
                    Ok(())
                }
            })
            .and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode)));
        drop(file);
        if let Err(e) = res {
            let _ = remove_missing_ok(&staged);
            return Err(e.into());
        }
        Ok(staged)
    }

    fn mark_present(
        &self,
        namespace: &str,
        digest: &Digest,
        target: &Path,
        persistent: bool,
    ) -> Result<(), CasError> {
        if persistent {
            self.refresh_file_mtime(target)?;
        }
        self.touch(namespace, digest)
    }

    /// Verify `staged` against `want`, move into `objects/` (0444), and touch `namespace`.
    pub fn commit(
        &self,
        namespace: &str,
        staged: &Path,
        want: &Digest,
    ) -> Result<PathBuf, CasError> {
        check_name("namespace", namespace)?;
        let _gc_guard = self.lock_gc_shared()?;
        self.commit_unlocked(namespace, staged, want)
    }

    fn commit_unlocked(
        &self,
        namespace: &str,
        staged: &Path,
        want: &Digest,
    ) -> Result<PathBuf, CasError> {
        let persistent = crate::gc::is_persistent_namespace(namespace);
        let verified = (|| {
            let mut file = open_plain_file(staged)?;
            verify_reader(&mut file, want)?;
            file.set_permissions(fs::Permissions::from_mode(0o444))?;
            Ok(())
        })();
        if let Err(error) = verified {
            remove_missing_ok(staged)?;
            return Err(error);
        }
        let _repair_lock = self.lock_object_repair()?;
        let target = self.object_path(want);
        self.object_dir(want)?;
        self.rename_into_object(staged, want, &target)?;
        self.mark_present(namespace, want, &target, persistent)?;
        self.publish.notify_published();
        Ok(target)
    }

    /// Store `reader`'s bytes under `want` (verified) and touch `namespace`.
    pub fn put(
        &self,
        namespace: &str,
        reader: &mut impl Read,
        want: &Digest,
    ) -> Result<PathBuf, CasError> {
        check_name("namespace", namespace)?;
        let persistent = crate::gc::is_persistent_namespace(namespace);
        let _gc_guard = self.lock_gc_shared()?;
        if self.has(want) {
            let target = self.object_path(want);
            self.mark_present(namespace, want, &target, persistent)?;
            return Ok(target);
        }
        let (mut file, staged) = self.temp_file("put")?;
        let written = io::copy(reader, &mut file).and_then(|_| file.flush());
        drop(file);
        if let Err(error) = written {
            remove_missing_ok(&staged)?;
            return Err(error.into());
        }
        self.commit_unlocked(namespace, &staged, want)
    }

    /// Store `bytes` under their SHA-256 digest.
    pub fn put_bytes(&self, namespace: &str, bytes: &[u8]) -> Result<Digest, CasError> {
        let digest = crate::sha256_of(bytes);
        self.put(namespace, &mut &bytes[..], &digest)?;
        Ok(digest)
    }

    /// Verification-aware, self-healing store of `bytes` under their SHA-256 digest.
    pub fn put_or_repair_bytes(
        &self,
        namespace: &str,
        bytes: &[u8],
    ) -> Result<(Digest, bool), CasError> {
        check_name("namespace", namespace)?;
        let digest = crate::sha256_of(bytes);
        let (_, stored) = self.put_or_repair_hashed_bytes(namespace, bytes, &digest)?;
        Ok((digest, stored))
    }

    pub(crate) fn put_or_repair_hashed_bytes(
        &self,
        namespace: &str,
        bytes: &[u8],
        digest: &Digest,
    ) -> Result<(PathBuf, bool), CasError> {
        self.put_or_repair_hashed_bytes_with_barrier(
            namespace,
            bytes,
            digest,
            WriteBarrier::Immediate,
        )
    }

    /// Self-healing store for pre-hashed bytes with caller-selected [`WriteBarrier`].
    pub fn put_or_repair_hashed_bytes_with_barrier(
        &self,
        namespace: &str,
        bytes: &[u8],
        digest: &Digest,
        barrier: WriteBarrier,
    ) -> Result<(PathBuf, bool), CasError> {
        check_name("namespace", namespace)?;
        let persistent = crate::gc::is_persistent_namespace(namespace);
        let _gc_guard = self.lock_gc_shared()?;
        let target = self.object_path(digest);
        let max_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let initial_probe = self.read_with_bounded(digest, OnDamage::Keep, max_len);
        if initial_probe.is_ok() {
            self.mark_present(namespace, digest, &target, persistent)?;
            return Ok((target, false));
        }
        let missing_on_probe = matches!(initial_probe, Err(ref e) if e.is_not_found());
        crate::digest::verify_bytes(bytes, digest)?;
        let staged = self.stage_temp_file(
            "repair",
            bytes,
            0o444,
            barrier == WriteBarrier::Immediate,
            persistent,
        )?;
        let publish = (|| -> Result<bool, CasError> {
            self.object_dir(digest)?;
            if missing_on_probe {
                match self.try_hardlink_into_object(&staged, digest, &target) {
                    Ok(()) => {
                        let _ = remove_missing_ok(&staged);
                        Self::finish_object_write_barrier(self, barrier, &target)?;
                        self.touch(namespace, digest)?;
                        return Ok(true);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let _repair_lock = self.lock_object_repair()?;
            if self
                .read_with_bounded(digest, OnDamage::Keep, max_len)
                .is_ok()
            {
                remove_missing_ok(&staged)?;
                self.mark_present(namespace, digest, &target, persistent)?;
                return Ok(false);
            }
            self.rename_into_object(&staged, digest, &target)?;
            Self::finish_object_write_barrier(self, barrier, &target)?;
            self.touch(namespace, digest)?;
            Ok(true)
        })();
        match publish {
            Ok(stored) => {
                if stored {
                    self.publish.notify_published();
                }
                Ok((target, stored))
            }
            Err(e) => {
                let _ = remove_missing_ok(&staged);
                Err(e)
            }
        }
    }

    fn finish_object_write_barrier(
        store: &Self,
        barrier: WriteBarrier,
        target: &Path,
    ) -> Result<(), CasError> {
        match barrier {
            WriteBarrier::Immediate => sync_parent_dir(target),
            WriteBarrier::DeferredToSyncStore => {
                #[cfg(target_os = "linux")]
                let _ = (store, target);
                #[cfg(not(target_os = "linux"))]
                store.record_deferred_sync(target)?;
                Ok(())
            }
        }
    }

    fn try_hardlink_into_object(
        &self,
        staged: &Path,
        digest: &Digest,
        target: &Path,
    ) -> io::Result<()> {
        match fs::hard_link(staged, target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.force_object_dir(digest).map_err(io::Error::from)?;
                fs::hard_link(staged, target)
            }
            Err(e) => Err(e),
        }
    }

    /// Hard-link verified `staged` (open as `file`) into `objects/` without copying.
    pub fn publish(
        &self,
        staged: &Path,
        file: &fs::File,
        verified: &Verified,
    ) -> Result<Publish, CasError> {
        let (opened, named) = (file.metadata()?, fs::symlink_metadata(staged)?);
        if !opened.is_file() || (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err(CasError::NotPlain(staged.to_path_buf()));
        }
        file.set_permissions(fs::Permissions::from_mode(0o444))?;
        let digest = verified.digest();
        let _gc_guard = self.lock_gc_shared()?;
        let _repair_lock = self.lock_object_repair()?;
        self.object_dir(digest)?;
        match self.try_hardlink_into_object(staged, digest, &self.object_path(digest)) {
            Ok(()) => {
                self.publish.notify_published();
                Ok(Publish::Created)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(Publish::Exists),
            Err(e) => Err(e.into()),
        }
    }

    fn force_object_dir(&self, digest: &Digest) -> Result<(), CasError> {
        self.ensure_sharded_dir("objects", digest)?;
        if let Some(slot) = shard_slot(digest).and_then(|idx| self.created_shards.get(idx)) {
            slot.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn ensure_sharded_dir(&self, kind: &str, digest: &Digest) -> Result<(), CasError> {
        let algo = self.root.join(kind).join(digest.algo().name());
        plain_dir(&algo)?;
        plain_dir(&algo.join(digest.shard()))
    }

    fn rename_into_object(
        &self,
        staged: &Path,
        digest: &Digest,
        target: &Path,
    ) -> Result<(), CasError> {
        match fs::rename(staged, target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.force_object_dir(digest)?;
                fs::rename(staged, target).map_err(CasError::from)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn object_dir(&self, digest: &Digest) -> Result<(), CasError> {
        if let Some(slot) = shard_slot(digest).and_then(|idx| self.created_shards.get(idx))
            && slot.load(Ordering::Relaxed)
        {
            return Ok(());
        }
        self.force_object_dir(digest)
    }

    pub(crate) fn chunk_index_dir(&self, digest: &Digest) -> Result<(), CasError> {
        self.ensure_sharded_dir("chunk-index", digest)
    }

    pub(crate) fn refresh_file_mtime(&self, path: &Path) -> Result<(), CasError> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(CasError::NotPlain(path.to_path_buf()));
        }
        let elapsed = self
            .now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let spec = rustix::fs::Timespec {
            tv_sec: i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(elapsed.subsec_nanos()),
        };
        let ts = rustix::fs::Timestamps {
            last_access: spec,
            last_modification: spec,
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            path,
            &ts,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(io::Error::from)?;
        Ok(())
    }

    pub(crate) fn read_plain_bytes(&self, path: &Path) -> Result<Vec<u8>, CasError> {
        let _ = &self.root;
        read_file_bounded(&mut open_plain_file(path)?, None, "plain file").map(|(b, _)| b)
    }

    pub(crate) fn read_plain_bytes_bounded(path: &Path, max: u64) -> Result<Vec<u8>, CasError> {
        read_file_bounded(&mut open_plain_file(path)?, Some(max), "bounded plain file")
            .map(|(b, _)| b)
    }

    /// Namespaces holding an access record of `digest`, sorted.
    pub fn namespaces_of(&self, digest: &Digest) -> Result<Vec<String>, CasError> {
        let mut found = Vec::new();
        for namespace in read_dir_or_empty(&self.root.join("access"))? {
            if !namespace.file_type()?.is_dir() {
                continue;
            }
            let record = namespace
                .path()
                .join(digest.algo().name())
                .join(digest.hex());
            match fs::symlink_metadata(&record) {
                Ok(_) => found.push(namespace.file_name().to_string_lossy().into_owned()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        found.sort();
        Ok(found)
    }

    /// Remove the object and its access record in every namespace.
    pub fn remove_object(&self, digest: &Digest) -> Result<bool, CasError> {
        let removed = remove_missing_ok(&self.object_path(digest))?;
        for namespace in read_dir_or_empty(&self.root.join("access"))? {
            if namespace.file_type()?.is_dir() {
                remove_missing_ok(
                    &namespace
                        .path()
                        .join(digest.algo().name())
                        .join(digest.hex()),
                )?;
            }
        }
        Ok(removed)
    }

    /// Every regular object file of `algo`, sorted by digest.
    pub fn objects(&self, algo: Algo) -> Result<Vec<ObjectEntry>, CasError> {
        scan_sharded_files(&self.root.join("objects"), algo, false)
    }

    fn open_gc_lock(&self) -> Result<fs::File, CasError> {
        let pins = self.root.join("pins");
        if !self.pins_dir_ready.load(Ordering::Acquire) {
            plain_dir(&pins)?;
            self.pins_dir_ready.store(true, Ordering::Release);
        }
        let lock_path = pins.join(GC_LOCK);
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match opts.open(&lock_path) {
            Ok(file) => Ok(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.pins_dir_ready.store(false, Ordering::Release);
                plain_dir(&pins)?;
                self.pins_dir_ready.store(true, Ordering::Release);
                Ok(opts.open(&lock_path)?)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Acquire the exclusive pin/GC lock.
    pub fn lock_gc(&self) -> Result<GcLock, CasError> {
        let file = self.open_gc_lock()?;
        file.lock()?;
        Ok(GcLock { _file: file })
    }

    /// Acquire the shared pin/GC lock.
    pub fn lock_gc_shared(&self) -> Result<GcSharedLock, CasError> {
        let file = self.open_gc_lock()?;
        file.lock_shared()?;
        Ok(GcSharedLock { _file: file })
    }

    /// Path to `<cas_root>/refs.journal.lock`.
    pub fn refs_journal_lock_path(&self) -> PathBuf {
        self.root.join(REFS_JOURNAL_LOCK)
    }

    /// Acquire the exclusive refs-journal lock (`O_NOFOLLOW`, mode `0600`).
    pub fn lock_refs_journal(&self) -> Result<RefsJournalLock, CasError> {
        Ok(RefsJournalLock {
            _file: open_exclusive_lock(&self.refs_journal_lock_path())?,
        })
    }

    /// Path to `<cas_root>/.repair.lock`.
    pub fn object_repair_lock_path(&self) -> PathBuf {
        self.root.join(OBJECT_REPAIR_LOCK)
    }

    /// Acquire the exclusive object-repair lock (`O_NOFOLLOW`, mode `0600`).
    pub fn lock_object_repair(&self) -> Result<ObjectRepairLock, CasError> {
        Ok(ObjectRepairLock {
            _file: open_exclusive_lock(&self.object_repair_lock_path())?,
        })
    }

    /// Atomically replace `pins/<owner>/<name>` with `digests` under the pin/GC lock.
    pub fn pin(&self, owner: &str, name: &str, digests: &[Digest]) -> Result<(), CasError> {
        check_name("pin owner", owner)?;
        check_name("pin name", name)?;
        let _lock = self.lock_gc()?;
        self.write_pin(owner, name, digests)
    }

    /// Union `digests` into `pins/<owner>/<name>` under the pin/GC lock.
    pub fn pin_add(&self, owner: &str, name: &str, digests: &[Digest]) -> Result<(), CasError> {
        check_name("pin owner", owner)?;
        check_name("pin name", name)?;
        let _lock = self.lock_gc()?;
        let path = self.root.join("pins").join(owner).join(name);
        let mut all = BTreeSet::new();
        match open_plain_file(&path) {
            Ok(mut file) => {
                let mut text = String::new();
                file.read_to_string(&mut text)?;
                all.extend(text.lines().filter_map(|l| Digest::parse(l).ok()));
            }
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
        all.extend(digests.iter().cloned());
        let all: Vec<Digest> = all.into_iter().collect();
        self.write_pin(owner, name, &all)
    }

    fn write_pin(&self, owner: &str, name: &str, digests: &[Digest]) -> Result<(), CasError> {
        use std::fmt::Write as _;
        let mut text = String::new();
        for d in digests {
            let _ = writeln!(text, "{d}");
        }
        self.write_pin_text(owner, name, &text)
    }

    pub(crate) fn write_pin_text(
        &self,
        owner: &str,
        name: &str,
        text: &str,
    ) -> Result<(), CasError> {
        let directory = self.root.join("pins").join(owner);
        plain_dir(&directory)?;
        let (mut file, staged) = loop {
            let staged = directory.join(format!(".pin-{}", unique_suffix()));
            match create_new(&staged) {
                Ok(file) => break (file, staged),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        };
        let written = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let published = written.and_then(|()| fs::rename(&staged, directory.join(name)));
        if let Err(e) = published {
            remove_missing_ok(&staged)?;
            return Err(e.into());
        }
        sync_parent_dir(&directory.join(name))?;
        Ok(())
    }

    /// Remove `pins/<owner>/<name>` under the pin/GC lock (missing is ok).
    pub fn unpin(&self, owner: &str, name: &str) -> Result<(), CasError> {
        check_name("pin owner", owner)?;
        check_name("pin name", name)?;
        let _lock = self.lock_gc()?;
        remove_missing_ok(&self.root.join("pins").join(owner).join(name))?;
        Ok(())
    }

    /// Sorted pin names under `pins/<owner>`.
    pub fn pin_names(&self, owner: &str) -> Result<Vec<String>, CasError> {
        check_name("pin owner", owner)?;
        let mut names: Vec<String> = read_dir_or_empty(&self.root.join("pins").join(owner))?
            .into_iter()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Every digest named by any pin file under `pins/`.
    pub fn pinned(&self) -> Result<BTreeSet<Digest>, CasError> {
        let mut pinned = BTreeSet::new();
        collect_pins(&self.root.join("pins"), &mut pinned)?;
        Ok(pinned)
    }
}

pub(crate) fn remove_missing_ok(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn is_shard(name: &str) -> bool {
    name.len() == 2 && name.bytes().all(is_lower_hex)
}

fn collect_pins(directory: &Path, pinned: &mut BTreeSet<Digest>) -> Result<(), CasError> {
    for entry in read_dir_or_empty(directory)? {
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_pins(&entry.path(), pinned)?;
            continue;
        }
        if !kind.is_file() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let mut text = String::new();
        match open_nofollow(&entry.path()).and_then(|mut f| f.read_to_string(&mut text)) {
            Ok(_) => pinned.extend(text.lines().filter_map(|l| Digest::parse(l.trim()).ok())),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn claim(root: &Path) -> Result<(), CasError> {
    let marker = root.join(CAS_MARKER);
    let claimed = || fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file());
    if claimed() {
        return Ok(());
    }
    match fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = root.parent().unwrap_or(Path::new("."));
            fs::create_dir_all(parent)?;
            let name = root.file_name().unwrap_or_default().to_string_lossy();
            let staged = parent.join(format!(".{name}.claim-{}", unique_suffix()));
            fs::DirBuilder::new().mode(0o700).create(&staged)?;
            fs::write(staged.join(CAS_MARKER), MARKER_TEXT)?;
            if fs::rename(&staged, root).is_err() {
                fs::remove_file(staged.join(CAS_MARKER))?;
                fs::remove_dir(&staged)?;
            }
        }
        Err(e) => return Err(e.into()),
        Ok(meta) if meta.is_dir() && fs::read_dir(root)?.next().is_none() => {
            match create_new(&marker) {
                Ok(mut f) => f.write_all(MARKER_TEXT.as_bytes())?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(_) => {}
    }
    claimed()
        .then_some(())
        .ok_or_else(|| CasError::NotCas(root.to_path_buf()))
}
