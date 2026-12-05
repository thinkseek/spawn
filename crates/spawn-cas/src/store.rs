//! The store: layout, objects, access records and pins.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

use crate::digest::{Digest, Verified, verify_reader};
use crate::{Algo, CasError};

/// The file that marks a directory as a store (the existing `CAS_MARKER`
/// of `spawn-host`'s `cas_dedup`).
pub const CAS_MARKER: &str = ".spawn-cas";

const MARKER_TEXT: &str = "spawn-cas v1\n";

/// The directories of the layout, under the root (`chunk-index/` frozen in D6 Phase 0).
const LAYOUT: [&str; 5] = ["objects", "chunk-index", "pins", "access", "tmp"];

/// The lock that orders [`Store::pin`] against [`Store::gc`]. Its name
/// starts with a dot, which no pin name can (it is never read as a pin).
const GC_LOCK: &str = ".lock";

/// The outer lock at the CAS root serializing a PostgreSQL ref-ledger
/// commit with the `refs.journal` append and with persistent GC's root
/// sweep (PR#399 R3 F2). It is distinct from the journal file's own
/// internal `flock`: callers hold this guard across the whole SQL
/// transaction, closure verification and journal append. The host's legacy
/// `.refs-journal.lock` name is unified onto this file.
pub const REFS_JOURNAL_LOCK: &str = "refs.journal.lock";

/// The lock serializing damage-driven object removal against
/// [`Store::put_or_repair_bytes`]'s bounded probe and staged rename
/// (PR#399 R5 P1-2). It is deliberately a separate file from
/// [`REFS_JOURNAL_LOCK`]: a checkpoint holds the journal lock across the
/// ledger commit and must never be re-entered through the repair path, and
/// the repair critical section only guards the object path itself.
const OBJECT_REPAIR_LOCK: &str = ".repair.lock";

/// The clock of access records and of temporary-file ages.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The system clock.
pub fn system_clock() -> Clock {
    Arc::new(SystemTime::now)
}

/// Whether `name` may be a pin owner, a pin name or a namespace:
/// `[A-Za-z0-9_][A-Za-z0-9._:-]{0,127}`.
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= 128
        && (first.is_ascii_alphanumeric() || *first == b'_')
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(byte))
}

pub(crate) fn check_name(what: &'static str, name: &str) -> Result<(), CasError> {
    if is_valid_name(name) {
        Ok(())
    } else {
        Err(CasError::BadName {
            what,
            name: name.to_string(),
        })
    }
}

/// A name no other call of this process uses: `<pid>-<n>`.
pub(crate) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A file opened for reading without following a symlink at its name and
/// without blocking on a FIFO.
pub(crate) fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// A new file at `path` (never an existing one, never through a symlink),
/// mode 0600.
fn create_new(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// `path` as a plain directory (made 0700 when missing); a symlink or a
/// file there is refused.
pub(crate) fn plain_dir(path: &Path) -> Result<(), CasError> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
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

/// The exclusive side of the pin/GC lock ([`Store::lock_gc`]), released on
/// drop.
#[derive(Debug)]
pub struct GcLock {
    _file: fs::File,
}

/// The shared side of the pin/GC lock ([`Store::lock_gc_shared`]), held
/// concurrently by persistent-namespace writes/reuses to serialize against
/// [`Store::gc`]'s exclusive lock.
#[derive(Debug)]
pub struct GcSharedLock {
    _file: fs::File,
}

/// The exclusive side of the refs-journal critical section
/// ([`Store::lock_refs_journal`]), released on drop. The OS lock is tied
/// to the open file description, so holding the `File` here keeps it.
#[derive(Debug)]
pub struct RefsJournalLock {
    _file: fs::File,
}

/// The exclusive side of the object-repair lock
/// ([`Store::lock_object_repair`]), released on drop. The OS lock is tied
/// to the open file description, so holding the `File` here keeps it.
#[derive(Debug)]
pub struct ObjectRepairLock {
    _file: fs::File,
}

/// The `(device, inode)` identity of an opened object inode.
type InodeIdentity = (u64, u64);

/// Capture the identity of the inode backing an opened object file.
fn opened_identity(file: &fs::File) -> Result<InodeIdentity, CasError> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

/// Remove `path` only when it still names the exact inode `opened` read
/// from. A repair writer may have atomically renamed a verified replacement
/// over the damaged path while this reader was hashing; an unconditional
/// `remove_file(path)` would unlink that fresh inode (PR#399 R5 P1-2).
/// A missing path is reported as `false`, matching
/// [`remove_missing_ok`].
pub(crate) fn remove_damaged_if_same_inode(path: &Path, opened: InodeIdentity) -> io::Result<bool> {
    let current = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if (current.dev(), current.ino()) != opened {
        // The path now names a different inode (a repair install won the
        // race): leave the replacement exactly where it was.
        return Ok(false);
    }
    remove_missing_ok(path)
}

/// What a verified read does with an object whose bytes do not hash to
/// its address. Either way the read is refused ([`CasError::Mismatch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDamage {
    /// Remove the object, so the next use is a miss and fetches it again:
    /// what every ordinary read does.
    Remove,
    /// Leave the store as it is: for queries that promise to write nothing
    /// (a conflict prediction, a diff), which must not delete evidence
    /// either.
    Keep,
}

/// How CAS object/index writes establish crash durability before returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteBarrier {
    /// Fsync the staged file and parent shard directory before returning.
    Immediate,
    /// Defer `sync_all()` until [`Store::sync_store`] runs (for D6 batch paths
    /// that unconditionally flush `sync_store()` before PG/journal publish).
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
    #[cfg(not(target_os = "linux"))]
    pending_syncs: std::sync::Mutex<PendingSyncs>,
    /// Runs in GC right after the pins were read (tests of the pin race).
    #[cfg(test)]
    pub(crate) after_pinned: Option<Box<dyn Fn() + Send + Sync>>,
}

fn new_shard_flags() -> Box<[AtomicBool; 256]> {
    Box::new(std::array::from_fn(|_| AtomicBool::new(false)))
}

fn shard_slot(digest: &Digest) -> Option<usize> {
    (digest.algo() == Algo::Sha256)
        .then(|| u8::from_str_radix(digest.shard(), 16).ok())
        .flatten()
        .map(usize::from)
}

impl fmt::Debug for Store {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Store")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// The store at `root`: made (marker first) when `root` is missing or
    /// an empty directory, opened when it carries [`CAS_MARKER`], refused
    /// otherwise ([`CasError::NotCas`]). The layout's directories are made
    /// when missing (0700). Safe from several processes at once.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, CasError> {
        let root = root.into();
        claim(&root)?;
        for directory in LAYOUT {
            plain_dir(&root.join(directory))?;
        }
        Ok(Self {
            root,
            clock: system_clock(),
            created_shards: new_shard_flags(),
            pins_dir_ready: AtomicBool::new(true),
            #[cfg(not(target_os = "linux"))]
            pending_syncs: std::sync::Mutex::new(PendingSyncs::default()),
            #[cfg(test)]
            after_pinned: None,
        })
    }

    /// The same store on another clock (tests replace it).
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Now, by the store's clock.
    pub fn now(&self) -> SystemTime {
        (self.clock)()
    }

    /// `tmp/`: where writes land before they are renamed into place.
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// Where the object `digest` lives (whether or not it exists).
    pub fn object_path(&self, digest: &Digest) -> PathBuf {
        self.root
            .join("objects")
            .join(digest.algo().name())
            .join(digest.shard())
            .join(digest.hex())
    }

    /// Where the chunk index for a chunked blob `file_digest` lives.
    pub fn chunk_index_path(&self, file_digest: &Digest) -> PathBuf {
        self.root
            .join("chunk-index")
            .join(file_digest.algo().name())
            .join(file_digest.shard())
            .join(file_digest.hex())
    }

    /// The access record of `digest` in namespace `namespace`.
    pub fn access_path(&self, namespace: &str, digest: &Digest) -> PathBuf {
        self.root
            .join("access")
            .join(namespace)
            .join(digest.algo().name())
            .join(digest.hex())
    }

    /// The resumable download of `digest` in `tmp/`.
    pub fn partial_path(&self, digest: &Digest) -> PathBuf {
        self.tmp_dir()
            .join(format!("{}-{}.part", digest.algo(), digest.hex()))
    }

    /// Whether the object exists as a regular file (not that it verifies).
    pub fn has(&self, digest: &Digest) -> bool {
        fs::symlink_metadata(self.object_path(digest)).is_ok_and(|meta| meta.is_file())
    }

    /// Whether the blob `digest` is present either as a single object or as a chunk index.
    pub fn has_blob(&self, digest: &Digest) -> bool {
        self.has(digest)
            || fs::symlink_metadata(self.chunk_index_path(digest)).is_ok_and(|meta| meta.is_file())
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
            if guard.objects.len() >= PENDING_SYNC_CAP || guard.dirs.len() >= 256 {
                Some(std::mem::take(&mut *guard))
            } else {
                None
            }
        };
        if let Some(batch) = overflow {
            Self::flush_sync_batch(batch)?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn flush_sync_batch(batch: PendingSyncs) -> Result<(), CasError> {
        for obj in batch.objects {
            match open_nofollow(&obj) {
                Ok(file) => file.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        for dir_path in batch.dirs {
            match open_nofollow(&dir_path) {
                Ok(dir) => dir.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Flush buffered object and index writes in this store's filesystem before
    /// publishing root references to PostgreSQL (D6 Phase 0 durability barrier).
    pub fn sync_store(&self) -> Result<(), CasError> {
        #[cfg(not(target_os = "linux"))]
        {
            let batch = {
                let mut guard = self
                    .pending_syncs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            Self::flush_sync_batch(batch)?;
        }
        let dir = open_nofollow(&self.root)?;
        #[cfg(target_os = "linux")]
        {
            rustix::fs::syncfs(&dir).map_err(io::Error::from)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            dir.sync_all()?;
        }
        Ok(())
    }

    /// The object, opened for reading: never through a symlink, never a
    /// special file ([`CasError::NotPlain`]); a missing object is an
    /// [`io::ErrorKind::NotFound`] ([`CasError::is_not_found`]).
    pub fn open_object(&self, digest: &Digest) -> Result<fs::File, CasError> {
        let path = self.object_path(digest);
        let file = open_nofollow(&path).map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                CasError::NotPlain(path.clone())
            } else {
                error.into()
            }
        })?;
        if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(CasError::NotPlain(path))
        }
    }

    /// Re-hash the stored object ([`CasError::Mismatch`] when it does not
    /// hash to its address). Nothing is removed.
    pub fn verify(&self, digest: &Digest) -> Result<(), CasError> {
        verify_reader(&mut self.open_object(digest)?, digest).map(drop)
    }

    /// Verify an opened object with constant memory, rewind it on success,
    /// and remove a mismatching old inode when `on_damage` says to.
    pub(crate) fn verify_and_open_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<fs::File, CasError> {
        let path = self.object_path(digest);
        let mut file = self.open_object(digest)?;
        let opened = opened_identity(&file)?;
        let result = verify_reader(&mut file, digest);
        if let Err(error) = result {
            if error.is_mismatch() && on_damage == OnDamage::Remove {
                let _repair_lock = self.lock_object_repair()?;
                remove_damaged_if_same_inode(&path, opened)?;
            }
            drop(file);
            return Err(error);
        }
        file.seek(io::SeekFrom::Start(0))?;
        Ok(file)
    }

    /// The object's bytes, verified. Damaged bytes are refused
    /// ([`CasError::Mismatch`]) and the object removed: the next use is a
    /// miss and fetches it again.
    pub fn read(&self, digest: &Digest) -> Result<Vec<u8>, CasError> {
        self.read_with(digest, OnDamage::Remove)
    }

    /// The object's bytes, verified; damaged bytes are refused
    /// ([`CasError::Mismatch`]) and then removed or kept as `on_damage` says.
    pub fn read_with(&self, digest: &Digest, on_damage: OnDamage) -> Result<Vec<u8>, CasError> {
        let path = self.object_path(digest);
        // Bind the opened `File` and capture its inode identity BEFORE
        // reading bytes: a concurrent repair may rename a replacement over
        // `path` while we hash (PR#399 R5 P1-2). The `File` must stay open
        // through the repair-lock acquire and the identity-guarded unlink
        // below so the pinned old inode cannot be reused/replaced behind
        // our back (PR#399 R6 P1-2).
        let mut file = self.open_object(digest)?;
        let opened = opened_identity(&file)?;
        let pre_size = file
            .metadata()
            .ok()
            .and_then(|meta| usize::try_from(meta.len()).ok())
            .unwrap_or(0)
            .min(16 << 20);
        let mut bytes = Vec::with_capacity(pre_size);
        file.read_to_end(&mut bytes)?;
        let result = match crate::digest::verify_bytes(&bytes, digest) {
            Ok(_) => Ok(bytes),
            Err(error) => {
                if error.is_mismatch() && on_damage == OnDamage::Remove {
                    // Serialize against `put_or_repair_bytes`'s probe +
                    // rename, then unlink only the exact inode we read.
                    let _repair_lock = self.lock_object_repair()?;
                    remove_damaged_if_same_inode(&path, opened)?;
                }
                Err(error)
            }
        };
        // Explicitly close the reader fd only after the damage arm has run.
        drop(file);
        result
    }

    /// Like [`Store::read_with`], but bounds the materialized read to
    /// `max_len` bytes (PR#399 R4 Fix 2: the plain-PUT dedup probe caps the
    /// check at the incoming request length, itself bounded by the 4 MiB
    /// single-object ceiling). An oversized/corrupt file named by a digest
    /// cannot drive an unbounded `read_to_end` allocation: the `fstat`
    /// length must be `<= max_len` and the read is capped at `max_len + 1`
    /// so a file that grows between metadata and read is still rejected.
    /// The returned bytes are SHA-256 verified against `digest`; a hash
    /// mismatch is handled per `on_damage` exactly as in [`Store::read_with`].
    pub fn read_with_bounded(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
        max_len: u64,
    ) -> Result<Vec<u8>, CasError> {
        let path = self.object_path(digest);
        let too_large = |actual: u64| CasError::TooLarge {
            kind: "CAS object",
            size: usize::try_from(actual).unwrap_or(usize::MAX),
            max: usize::try_from(max_len).unwrap_or(usize::MAX),
        };
        let mut file = open_nofollow(&path).map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                CasError::NotPlain(path.clone())
            } else {
                error.into()
            }
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(CasError::NotPlain(path.clone()));
        }
        // Capture the opened inode identity before any read so the damage
        // removal can refuse to unlink a repair replacement (P1-2).
        let opened = (meta.dev(), meta.ino());
        if meta.len() > max_len {
            return Err(too_large(meta.len()));
        }
        let pre_size = usize::try_from(meta.len().min(max_len))
            .unwrap_or(0)
            .min(16 << 20);
        let mut bytes = Vec::with_capacity(pre_size);
        // `by_ref()` keeps the owned `File` alive: a bare `file.take(..)`
        // would move the `File` into the `Take` wrapper and close the fd at
        // the end of the statement, before the mismatch arm can hold the
        // repair lock and run the inode identity guard (PR#399 R6 P1-2).
        io::Read::by_ref(&mut file)
            .take(max_len + 1)
            .read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_len {
            return Err(too_large(u64::try_from(bytes.len()).unwrap_or(u64::MAX)));
        }
        let result = match crate::digest::verify_bytes(&bytes, digest) {
            Ok(_) => Ok(bytes),
            Err(error) => {
                if error.is_mismatch() && on_damage == OnDamage::Remove {
                    // The reader fd is still open on the exact old inode;
                    // hold it across the lock + identity-guarded unlink.
                    let _repair_lock = self.lock_object_repair()?;
                    remove_damaged_if_same_inode(&path, opened)?;
                }
                Err(error)
            }
        };
        drop(file);
        result
    }

    /// Record a use of `digest` in `namespace`, by the store's clock (not
    /// `atime`).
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
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let namespace_dir = self.root.join("access").join(namespace);
                plain_dir(&namespace_dir)?;
                plain_dir(&namespace_dir.join(digest.algo().name()))?;
                open()?
            }
            Err(error) => return Err(error.into()),
        };
        let now = self.now();
        file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))?;
        Ok(())
    }

    /// A new, empty file in `tmp/` named `<prefix>-<pid>-<n>`, mode 0600.
    pub fn temp_file(&self, prefix: &str) -> Result<(fs::File, PathBuf), CasError> {
        loop {
            let path = self.tmp_dir().join(format!("{prefix}-{}", unique_suffix()));
            match create_new(&path) {
                Ok(file) => return Ok((file, path)),
                // A dead process of the same pid left it: another name.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Verify the file at `staged` against `want` and move it into
    /// `objects/` (mode 0444, `rename`, no fsync), recording a use in
    /// `namespace`. A file that does not hash to `want`, or cannot be
    /// verified, is removed and the error returned.
    pub fn commit(
        &self,
        namespace: &str,
        staged: &Path,
        want: &Digest,
    ) -> Result<PathBuf, CasError> {
        check_name("namespace", namespace)?;
        let _gc_guard = crate::gc::is_persistent_namespace(namespace)
            .then(|| self.lock_gc_shared())
            .transpose()?;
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
            let mut file = open_nofollow(staged)?;
            if !file.metadata()?.is_file() {
                return Err(CasError::NotPlain(staged.to_path_buf()));
            }
            verify_reader(&mut file, want)?;
            file.set_permissions(fs::Permissions::from_mode(0o444))?;
            Ok(())
        })();
        if let Err(error) = verified {
            remove_missing_ok(staged)?;
            return Err(error);
        }
        // Serialize the staged-verify + atomic rename install against the
        // damage-removal path's repair lock (PR#399 R6 P1-1). Lock order is
        // gc_shared (taken by `commit`/`put` for persistent namespaces) ->
        // repair_lock, matching `put_or_repair_bytes`. The staged bytes were
        // already verified above without re-entering this lock.
        let _repair_lock = self.lock_object_repair()?;
        let target = self.object_path(want);
        self.object_dir(want)?;
        self.rename_into_object(staged, want, &target)?;
        if persistent {
            self.refresh_file_mtime(&target)?;
        }
        self.touch(namespace, want)?;
        Ok(target)
    }

    /// Store the bytes of `reader` under `want`, verified on the way in,
    /// and record a use in `namespace`. An object already there is kept
    /// (and its use recorded).
    pub fn put(
        &self,
        namespace: &str,
        reader: &mut impl Read,
        want: &Digest,
    ) -> Result<PathBuf, CasError> {
        check_name("namespace", namespace)?;
        let persistent = crate::gc::is_persistent_namespace(namespace);
        let _gc_guard = persistent.then(|| self.lock_gc_shared()).transpose()?;
        if self.has(want) {
            if persistent {
                self.refresh_file_mtime(&self.object_path(want))?;
            }
            self.touch(namespace, want)?;
            return Ok(self.object_path(want));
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

    /// Verification-aware, self-healing store of `bytes` under their
    /// SHA-256 digest (PR#399 R3 F1d).
    ///
    /// - If the target object already exists and verifies
    ///   ([`OnDamage::Keep`], so a corrupt target is not deleted by the
    ///   probe), this is a dedup: its mtime is refreshed and a use is
    ///   recorded; the answer is `(digest, false)`.
    /// - If the target is missing or corrupt, the bytes are staged in
    ///   `tmp/`, flushed, `sync_all`ed, made read-only (`0444`), renamed
    ///   over the target (an existing `0444` inode is replaced because the
    ///   shard directory is writable), and the parent shard directory is
    ///   fsynced. The answer is `(digest, true)` — a freshly written or
    ///   repaired object.
    ///
    /// The gateway's plain/chunk PUT path uses this so re-PUTting a corrupt
    /// chunk or object repairs it and reports `stored: true`.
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

    /// Pre-hashed variant used by blob/chunk import, where the caller has
    /// already computed the content digest while streaming the source.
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

    /// [`Self::put_or_repair_bytes`] for pre-hashed bytes with caller-selected
    /// [`WriteBarrier`], avoiding per-object double `fsync()` when batched before
    /// [`Store::sync_store`] and bypassing `.repair.lock` on uncontended new
    /// installs via `hard_link`.
    pub fn put_or_repair_hashed_bytes_with_barrier(
        &self,
        namespace: &str,
        bytes: &[u8],
        digest: &Digest,
        barrier: WriteBarrier,
    ) -> Result<(PathBuf, bool), CasError> {
        check_name("namespace", namespace)?;
        let persistent = crate::gc::is_persistent_namespace(namespace);
        let _gc_guard = persistent.then(|| self.lock_gc_shared()).transpose()?;
        let target = self.object_path(digest);
        let max_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        // Fast-path dedup: an existing, verified immutable object needs neither
        // repair lock nor temp staging (unlocked probe sits under `_gc_guard`).
        let initial_probe = self.read_with_bounded(digest, OnDamage::Keep, max_len);
        if initial_probe.is_ok() {
            if persistent {
                self.refresh_file_mtime(&target)?;
            }
            self.touch(namespace, digest)?;
            return Ok((target, false));
        }
        let missing_on_probe = matches!(initial_probe, Err(ref error) if error.is_not_found());

        // Stage (and fsync when Immediate) outside `.repair.lock` so concurrent
        // writers do not serialize before atomic install.
        let (mut file, staged) = self.temp_file("repair")?;
        let now = self.now();
        let write_result = file
            .write_all(bytes)
            .and_then(|()| file.flush())
            .and_then(|()| {
                if barrier == WriteBarrier::Immediate {
                    file.sync_all()?;
                }
                Ok(())
            })
            .and_then(|()| {
                if persistent {
                    file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))?;
                }
                Ok(())
            })
            .and_then(|()| file.set_permissions(fs::Permissions::from_mode(0o444)));
        drop(file);
        if let Err(error) = write_result {
            remove_missing_ok(&staged)?;
            return Err(error.into());
        }
        if let Err(error) = self.object_dir(digest) {
            let _ = remove_missing_ok(&staged);
            return Err(error);
        }

        // Fast-path install for absent objects: `hard_link` succeeds only when
        // no entry exists yet, avoiding global `.repair.lock` and a second probe
        // while staying race-safe against `OnDamage::Remove` inode checks.
        if missing_on_probe {
            match self.try_hardlink_into_object(&staged, digest, &target) {
                Ok(()) => {
                    let _ = remove_missing_ok(&staged);
                    Self::finish_object_write_barrier(self, barrier, &target)?;
                    self.touch(namespace, digest)?;
                    return Ok((target, true));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    let _ = remove_missing_ok(&staged);
                    return Err(error.into());
                }
            }
        }

        // Repair or raced path under `.repair.lock`: serialize against
        // `OnDamage::Remove` unlinks and replace atomically via `rename`.
        let _repair_lock = match self.lock_object_repair() {
            Ok(guard) => guard,
            Err(error) => {
                let _ = remove_missing_ok(&staged);
                return Err(error);
            }
        };
        if self
            .read_with_bounded(digest, OnDamage::Keep, max_len)
            .is_ok()
        {
            remove_missing_ok(&staged)?;
            if persistent {
                self.refresh_file_mtime(&target)?;
            }
            self.touch(namespace, digest)?;
            return Ok((target, false));
        }
        if let Err(error) = self.rename_into_object(&staged, digest, &target) {
            let _ = remove_missing_ok(&staged);
            return Err(error);
        }
        Self::finish_object_write_barrier(self, barrier, &target)?;
        self.touch(namespace, digest)?;
        Ok((target, true))
    }

    fn finish_object_write_barrier(
        store: &Self,
        barrier: WriteBarrier,
        target: &Path,
    ) -> Result<(), CasError> {
        match barrier {
            WriteBarrier::Immediate => {
                if let Some(parent) = target.parent() {
                    let dir = open_nofollow(parent)?;
                    dir.sync_all()?;
                }
                Ok(())
            }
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
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Err(dir_err) = self.force_object_dir(digest) {
                    return Err(io::Error::from(dir_err));
                }
                fs::hard_link(staged, target)
            }
            Err(error) => Err(error),
        }
    }

    /// Name the object `verified` from `staged`, the file `file` is open
    /// on, whose bytes the caller verified ([`verify_reader`]) without
    /// copying them again: `staged` is made 0444 and hard-linked as the
    /// object, which never replaces one already there
    /// ([`Publish::Exists`]). `staged` stays; the caller removes it.
    /// No access record is written (the caller's lifecycle owns the object
    /// until it records a use).
    pub fn publish(
        &self,
        staged: &Path,
        file: &fs::File,
        verified: &Verified,
    ) -> Result<Publish, CasError> {
        let opened = file.metadata()?;
        let named = fs::symlink_metadata(staged)?;
        if !opened.is_file() || (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err(CasError::NotPlain(staged.to_path_buf()));
        }
        file.set_permissions(fs::Permissions::from_mode(0o444))?;
        let digest = verified.digest();
        let _gc_guard = self.lock_gc_shared()?;
        let _repair_lock = self.lock_object_repair()?;
        self.object_dir(digest)?;
        let target = self.object_path(digest);
        match fs::hard_link(staged, &target) {
            Ok(()) => Ok(Publish::Created),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(Publish::Exists),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.force_object_dir(digest)?;
                match fs::hard_link(staged, &target) {
                    Ok(()) => Ok(Publish::Created),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(Publish::Exists),
                    Err(err) => Err(err.into()),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn force_object_dir(&self, digest: &Digest) -> Result<(), CasError> {
        let algo = self.root.join("objects").join(digest.algo().name());
        plain_dir(&algo)?;
        plain_dir(&algo.join(digest.shard()))?;
        if let Some(slot) = shard_slot(digest).and_then(|idx| self.created_shards.get(idx)) {
            slot.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn rename_into_object(
        &self,
        staged: &Path,
        digest: &Digest,
        target: &Path,
    ) -> Result<(), CasError> {
        match fs::rename(staged, target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.force_object_dir(digest)?;
                fs::rename(staged, target).map_err(CasError::from)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Make `objects/<algo>/<2 hex>/` for `digest`, skipping redundant directory
    /// `mkdir`/`lstat` syscalls once the shard has been confirmed on this [`Store`].
    pub(crate) fn object_dir(&self, digest: &Digest) -> Result<(), CasError> {
        if let Some(slot) = shard_slot(digest).and_then(|idx| self.created_shards.get(idx))
            && slot.load(Ordering::Relaxed)
        {
            return Ok(());
        }
        self.force_object_dir(digest)
    }

    /// Make `chunk-index/<algo>/<2 hex>/` for `digest`.
    pub(crate) fn chunk_index_dir(&self, digest: &Digest) -> Result<(), CasError> {
        let algo = self.root.join("chunk-index").join(digest.algo().name());
        plain_dir(&algo)?;
        plain_dir(&algo.join(digest.shard()))
    }

    /// Refresh an immutable regular file's access/modification timestamps to
    /// [`Store::now`], refusing symlinks and special files.
    pub(crate) fn refresh_file_mtime(&self, path: &Path) -> Result<(), CasError> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(CasError::NotPlain(path.to_path_buf()));
        }
        let elapsed = self
            .now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX);
        let nsec = i64::from(elapsed.subsec_nanos());
        let ts = rustix::fs::Timestamps {
            last_access: rustix::fs::Timespec {
                tv_sec: secs,
                tv_nsec: nsec,
            },
            last_modification: rustix::fs::Timespec {
                tv_sec: secs,
                tv_nsec: nsec,
            },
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

    /// Read a file safely from `path` without following symlinks and verifying
    /// it is a regular file.
    pub(crate) fn read_plain_bytes(&self, path: &Path) -> Result<Vec<u8>, CasError> {
        let _ = &self.root;
        let mut file = open_nofollow(path).map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                CasError::NotPlain(path.to_path_buf())
            } else {
                error.into()
            }
        })?;
        if !file.metadata()?.is_file() {
            return Err(CasError::NotPlain(path.to_path_buf()));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Like [`Store::read_plain_bytes`] but refuses to materialize more than
    /// `max` bytes (PR#399 R3 F1a: the chunk-index read is capped at the
    /// 4 MiB single-object cap).
    ///
    /// Two independent guards bound allocation: the `fstat` length must be
    /// `<= max` (a sparse or oversized index is rejected before reading), and
    /// the read is capped at `max + 1` bytes so a file whose metadata lies
    /// or that grows between `fstat` and read is still rejected rather than
    /// read unbounded into memory.
    pub(crate) fn read_plain_bytes_bounded(path: &Path, max: u64) -> Result<Vec<u8>, CasError> {
        let too_large = |actual: u64| CasError::TooLarge {
            kind: "bounded plain file",
            size: usize::try_from(actual).unwrap_or(usize::MAX),
            max: usize::try_from(max).unwrap_or(usize::MAX),
        };
        let file = open_nofollow(path).map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                CasError::NotPlain(path.to_path_buf())
            } else {
                error.into()
            }
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(CasError::NotPlain(path.to_path_buf()));
        }
        if meta.len() > max {
            return Err(too_large(meta.len()));
        }
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max {
            return Err(too_large(u64::try_from(bytes.len()).unwrap_or(u64::MAX)));
        }
        Ok(bytes)
    }

    /// The namespaces holding an access record of `digest`, sorted: the
    /// users that store it (`artifacts`, `base-cache`, `backup`, `data`,
    /// ...). An object with none belongs to no namespace's lifecycle.
    pub fn namespaces_of(&self, digest: &Digest) -> Result<Vec<String>, CasError> {
        let access = self.root.join("access");
        let namespaces = match fs::read_dir(&access) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut found = Vec::new();
        for namespace in namespaces {
            let namespace = namespace?;
            if !namespace.file_type()?.is_dir() {
                continue;
            }
            let record = namespace
                .path()
                .join(digest.algo().name())
                .join(digest.hex());
            match fs::symlink_metadata(&record) {
                Ok(_) => found.push(namespace.file_name().to_string_lossy().into_owned()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        found.sort();
        Ok(found)
    }

    /// Remove only the object file, never an access record (for an object
    /// no namespace records). Whether it was there.
    pub fn remove_object_file(&self, digest: &Digest) -> Result<bool, CasError> {
        Ok(remove_missing_ok(&self.object_path(digest))?)
    }

    /// Remove the object, then its access record in every namespace
    /// (crash-only: a record left behind names nothing and goes in the next
    /// GC). Whether the object was there.
    pub fn remove_object(&self, digest: &Digest) -> Result<bool, CasError> {
        let removed = remove_missing_ok(&self.object_path(digest))?;
        let access = self.root.join("access");
        let namespaces = match fs::read_dir(&access) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(removed),
            Err(error) => return Err(error.into()),
        };
        for namespace in namespaces {
            let namespace = namespace?;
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

    /// Every object of `algo`: only regular files named `<64 hex>` in their
    /// own `<2 hex>` shard (anything else under `objects/` is left alone).
    pub fn objects(&self, algo: Algo) -> Result<Vec<ObjectEntry>, CasError> {
        let directory = self.root.join("objects").join(algo.name());
        let shards = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut found = Vec::new();
        for shard in shards {
            let shard = shard?;
            let shard_name = shard.file_name().to_string_lossy().into_owned();
            if !is_shard(&shard_name) || !shard.file_type()?.is_dir() {
                continue;
            }
            for object in fs::read_dir(shard.path())? {
                let object = object?;
                let name = object.file_name().to_string_lossy().into_owned();
                if !crate::is_hex64(&name) || !name.starts_with(&shard_name) {
                    continue;
                }
                let path = object.path();
                let meta = match fs::symlink_metadata(&path) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                if meta.is_file() {
                    found.push(ObjectEntry {
                        digest: Digest::from_parts(algo, &name)?,
                        path,
                        meta,
                    });
                }
            }
        }
        found.sort_by(|left, right| left.digest.cmp(&right.digest));
        Ok(found)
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
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.pins_dir_ready.store(false, Ordering::Release);
                plain_dir(&pins)?;
                self.pins_dir_ready.store(true, Ordering::Release);
                Ok(opts.open(&lock_path)?)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The exclusive side of the pin/GC lock: held by [`Store::pin`] and
    /// [`Store::gc`], and by any other caller that deletes objects by what
    /// is pinned (read the pins after taking it).
    pub fn lock_gc(&self) -> Result<GcLock, CasError> {
        let file = self.open_gc_lock()?;
        file.lock()?;
        Ok(GcLock { _file: file })
    }

    /// The shared side of the pin/GC lock: held concurrently by persistent
    /// write/reuse operations so [`Store::gc`] cannot delete a shared object
    /// between existence check and persistent access-record publication.
    pub fn lock_gc_shared(&self) -> Result<GcSharedLock, CasError> {
        let file = self.open_gc_lock()?;
        file.lock_shared()?;
        Ok(GcSharedLock { _file: file })
    }

    /// Path to the outer refs-journal lock at `<cas_root>/refs.journal.lock`.
    pub fn refs_journal_lock_path(&self) -> PathBuf {
        self.root.join(REFS_JOURNAL_LOCK)
    }

    /// Acquire an exclusive OS-level lock on `<cas_root>/refs.journal.lock`.
    ///
    /// This is the single cross-process critical section for a remote
    /// checkpoint / D6 ref advance: the caller holds the guard across the
    /// closure verification, the PostgreSQL ref-ledger commit and the
    /// `refs.journal` append, and persistent GC takes the same lock before
    /// collecting roots (PR#399 R3 F2). The lock file is opened
    /// `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, mode `0600`, created when
    /// absent; a symlink at the lock path is refused.
    pub fn lock_refs_journal(&self) -> Result<RefsJournalLock, CasError> {
        let path = self.refs_journal_lock_path();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    CasError::NotPlain(path.clone())
                } else {
                    error.into()
                }
            })?;
        if !file.metadata()?.is_file() {
            return Err(CasError::NotPlain(path));
        }
        file.lock()?;
        Ok(RefsJournalLock { _file: file })
    }

    /// Path to the object-repair lock at `<cas_root>/.repair.lock`.
    pub fn object_repair_lock_path(&self) -> PathBuf {
        self.root.join(OBJECT_REPAIR_LOCK)
    }

    /// Acquire an exclusive OS-level lock on `<cas_root>/.repair.lock`.
    ///
    /// This is the cross-process critical section between a damaged-object
    /// removal (`read_with`/`read_with_bounded` with [`OnDamage::Remove`])
    /// and [`Store::put_or_repair_bytes`]'s bounded probe plus staged
    /// rename install (PR#399 R5 P1-2). The lock file is opened
    /// `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, mode `0600`, created when
    /// absent; a symlink at the lock path is refused. It is distinct from
    /// [`Store::lock_refs_journal`] to avoid any re-entrant lock ordering
    /// between checkpoint replay and object repair.
    pub fn lock_object_repair(&self) -> Result<ObjectRepairLock, CasError> {
        let path = self.object_repair_lock_path();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    CasError::NotPlain(path.clone())
                } else {
                    error.into()
                }
            })?;
        if !file.metadata()?.is_file() {
            return Err(CasError::NotPlain(path));
        }
        file.lock()?;
        Ok(ObjectRepairLock { _file: file })
    }

    /// Write `pins/<owner>/<name>`: one digest per line, replaced whole
    /// (temporary file and `rename`). It waits for a GC pass that is
    /// running, and never interleaves with one.
    pub fn pin(&self, owner: &str, name: &str, digests: &[Digest]) -> Result<(), CasError> {
        check_name("pin owner", owner)?;
        check_name("pin name", name)?;
        let _lock = self.lock_gc()?;
        self.write_pin(owner, name, digests)
    }

    /// Add `digests` to `pins/<owner>/<name>`, beside what it already
    /// names. The pin is read, unioned and replaced under one hold of the
    /// pin/GC lock, so two writers at once never drop each other's
    /// addition and no GC pass sees the pin half-written. A pin that is
    /// not there yet names only `digests`; a line of it that is no digest
    /// pins nothing, as [`Store::pinned`] reads it.
    pub fn pin_add(&self, owner: &str, name: &str, digests: &[Digest]) -> Result<(), CasError> {
        check_name("pin owner", owner)?;
        check_name("pin name", name)?;
        let _lock = self.lock_gc()?;
        let path = self.root.join("pins").join(owner).join(name);
        let mut all: BTreeSet<Digest> = BTreeSet::new();
        let mut text = String::new();
        match open_nofollow(&path).and_then(|mut file| {
            if file.metadata()?.is_file() {
                file.read_to_string(&mut text)?;
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::InvalidInput))
            }
        }) {
            Ok(()) => all.extend(text.lines().filter_map(|line| Digest::parse(line).ok())),
            // Never pinned, or unpinned meanwhile: the addition is the pin.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(CasError::NotPlain(path));
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                return Err(CasError::NotPlain(path));
            }
            Err(error) => return Err(error.into()),
        }
        all.extend(digests.iter().cloned());
        let all: Vec<Digest> = all.into_iter().collect();
        self.write_pin(owner, name, &all)
    }

    /// `pins/<owner>/<name>` written whole, under a hold of the pin/GC
    /// lock its caller took: staged beside it and renamed over it, so a
    /// reader sees one list or the other, never half of one.
    fn write_pin(&self, owner: &str, name: &str, digests: &[Digest]) -> Result<(), CasError> {
        let text = digests.iter().fold(String::new(), |mut text, digest| {
            text.push_str(&digest.to_string());
            text.push('\n');
            text
        });
        let directory = self.root.join("pins").join(owner);
        plain_dir(&directory)?;
        let (mut file, staged) = loop {
            let staged = directory.join(format!(".pin-{}", unique_suffix()));
            match create_new(&staged) {
                Ok(file) => break (file, staged),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        };
        let written = file.write_all(text.as_bytes());
        drop(file);
        let placed = written.and_then(|()| fs::rename(&staged, directory.join(name)));
        if let Err(error) = placed {
            remove_missing_ok(&staged)?;
            return Err(error.into());
        }
        Ok(())
    }

    /// Remove `pins/<owner>/<name>`; a missing pin is no error. Taken
    /// under the pin/GC lock, as [`Store::pin`] and [`Store::pin_add`]
    /// are: an unpin that landed between `pin_add`'s read of a pin and
    /// its replacement would be undone by that replacement, and no GC
    /// pass sees a pin half-removed. Never called while that lock is
    /// already held (`spawn-cli`'s IPC pin writer holds it and writes the
    /// pin file itself for the same reason).
    pub fn unpin(&self, owner: &str, name: &str) -> Result<(), CasError> {
        check_name("pin owner", owner)?;
        check_name("pin name", name)?;
        let _lock = self.lock_gc()?;
        remove_missing_ok(&self.root.join("pins").join(owner).join(name))?;
        Ok(())
    }

    /// The pin names of `owner`, sorted.
    pub fn pin_names(&self, owner: &str) -> Result<Vec<String>, CasError> {
        check_name("pin owner", owner)?;
        let entries = match fs::read_dir(self.root.join("pins").join(owner)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// Every digest named by any pin file under `pins/`. A line that does
    /// not parse is ignored (a torn pin file pins less than it says, never
    /// more); a pin file that cannot be read is an error, so a pass never
    /// evicts on a guess.
    pub fn pinned(&self) -> Result<BTreeSet<Digest>, CasError> {
        let mut pinned = BTreeSet::new();
        collect_pins(&self.root.join("pins"), &mut pinned)?;
        Ok(pinned)
    }
}

/// Remove the file at `path`; whether it was there.
pub(crate) fn remove_missing_ok(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `name` is a shard: two lowercase hex digits.
pub(crate) fn is_shard(name: &str) -> bool {
    name.len() == 2
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn collect_pins(directory: &Path, pinned: &mut BTreeSet<Digest>) -> Result<(), CasError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        if kind.is_dir() {
            collect_pins(&entry.path(), pinned)?;
            continue;
        }
        if !kind.is_file() || name.to_string_lossy().starts_with('.') {
            continue;
        }
        let mut text = String::new();
        match open_nofollow(&entry.path()).and_then(|mut file| file.read_to_string(&mut text)) {
            Ok(_) => {}
            // Unpinned meanwhile.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            // Not UTF-8: no line of it is a digest.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(error.into()),
        }
        pinned.extend(
            text.lines()
                .filter_map(|line| Digest::parse(line.trim()).ok()),
        );
    }
    Ok(())
}

/// Make `root` a store (marker included), or refuse a non-empty directory
/// that is not one.
fn claim(root: &Path) -> Result<(), CasError> {
    let marker = root.join(CAS_MARKER);
    let claimed = || fs::symlink_metadata(&marker).is_ok_and(|meta| meta.is_file());
    if claimed() {
        return Ok(());
    }
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Built beside its name with the marker inside, then renamed
            // into place: a store is never seen without its marker.
            let parent = root.parent().unwrap_or(Path::new("."));
            fs::create_dir_all(parent)?;
            let name = root.file_name().unwrap_or_default().to_string_lossy();
            let staged = parent.join(format!(".{name}.claim-{}", unique_suffix()));
            fs::DirBuilder::new().mode(0o700).create(&staged)?;
            fs::write(staged.join(CAS_MARKER), MARKER_TEXT)?;
            if fs::rename(&staged, root).is_err() {
                // Another opener made it first.
                fs::remove_file(staged.join(CAS_MARKER))?;
                fs::remove_dir(&staged)?;
            }
        }
        Err(error) => return Err(error.into()),
        Ok(meta) if meta.is_dir() && fs::read_dir(root)?.next().is_none() => {
            // An empty directory: the marker is the first thing in it (an
            // opener that loses the race finds the winner's).
            match create_new(&marker) {
                Ok(mut file) => file.write_all(MARKER_TEXT.as_bytes())?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(_) => {}
    }
    if claimed() {
        Ok(())
    } else {
        Err(CasError::NotCas(root.to_path_buf()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchStore(PathBuf);

    impl ScratchStore {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "spawn-cas-store-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn deferred_write_barrier_syncs_and_repairs_corrupt_target() {
        let scratch = ScratchStore::new("deferred-barrier");
        let store = Store::open(scratch.path()).expect("open");

        let payload = b"wave3 deferred barrier payload";
        let digest = crate::sha256_of(payload);
        let (path, stored) = store
            .put_or_repair_hashed_bytes_with_barrier(
                crate::NS_BLOB,
                payload,
                &digest,
                WriteBarrier::DeferredToSyncStore,
            )
            .expect("deferred write");
        assert!(stored);
        assert_eq!(store.read(&digest).expect("read deferred"), payload);

        store.sync_store().expect("sync_store");
        assert_eq!(store.read(&digest).expect("read after sync"), payload);

        // Corrupt target on disk and verify repair path replaces it atomically.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("writable");
        fs::write(&path, b"corrupt-bytes").expect("overwrite corrupt");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("readonly");

        let (_, repaired) = store
            .put_or_repair_hashed_bytes_with_barrier(
                crate::NS_BLOB,
                payload,
                &digest,
                WriteBarrier::DeferredToSyncStore,
            )
            .expect("repair corrupt object");
        assert!(repaired);
        store.sync_store().expect("sync_store after repair");
        assert_eq!(store.read(&digest).expect("read repaired"), payload);
    }

    #[test]
    fn refresh_file_mtime_updates_readonly_file_and_refuses_symlink() {
        let scratch = ScratchStore::new("mtime-0444");
        let fixed = std::sync::Arc::new(|| {
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
        });
        let store = Store::open(scratch.path()).expect("open").with_clock(fixed);
        let payload = b"readonly mtime payload";
        let digest = crate::sha256_of(payload);
        let (target, _) = store
            .put_or_repair_hashed_bytes_with_barrier(
                crate::NS_BLOB,
                payload,
                &digest,
                WriteBarrier::Immediate,
            )
            .expect("write");
        store.refresh_file_mtime(&target).expect("refresh 0444");
        let mtime = fs::symlink_metadata(&target)
            .expect("meta")
            .modified()
            .expect("modified");
        assert_eq!(
            mtime,
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
        );

        let link = scratch.path().join("tmp/sym");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(matches!(
            store.refresh_file_mtime(&link),
            Err(CasError::NotPlain(_))
        ));
    }
}
