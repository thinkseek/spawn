//! A result's files (section 3.5): the log streams from the socket to
//! `SPAWN_NODE_RESULTS/<job>.<epoch>/log.part`, hashed and counted as it
//! goes (never held in memory), and is checked against `log_bytes` and
//! `log_sha256`; then it is synced and renamed to `log`. An agent's bundle
//! follows the log the same way (`bundle.part`, at most 64 MiB, checked
//! against `agent_return`'s length and SHA-256, renamed to `bundle`). Last
//! the metadata line is written to `meta.json` (synced, renamed), so
//! `meta.json` is the commit point — all before the ledger is told. When
//! the ledger says the lease moved, the files this request wrote are
//! removed again. The spool holds at most [`SPOOL_CAP_BYTES`]: an upload
//! reserves its bytes first ([`Spool::reserve`]), so uploads running at
//! once never pass it together.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustix::fs::{Mode, OFlags};

use sha2::{Digest as _, Sha256};
use spawn_node_proto::Limit;
use spawn_node_proto::codec::hex;

/// The log's file once whole.
pub const LOG: &str = "log";
/// The log while it streams.
pub const LOG_PART: &str = "log.part";
/// An agent's git bundle once whole.
pub const BUNDLE: &str = "bundle";
/// The bundle while it streams.
pub const BUNDLE_PART: &str = "bundle.part";
/// The metadata line, as received.
pub const META: &str = "meta.json";
const META_PART: &str = "meta.json.part";
/// The files an upload writes before it renames them: its own while it
/// runs, and no other `.part` ever is.
const UPLOAD_PARTS: [&str; 3] = [LOG_PART, BUNDLE_PART, META_PART];
/// Every file of a stored result, as [`store`] writes it: an upload that
/// writes the result counts all of them as its reservation.
const RESULT_FILES: [&str; 6] = [LOG_PART, LOG, BUNDLE_PART, BUNDLE, META_PART, META];
/// What an upload writing anew removes first: a result an earlier upload
/// left without its `meta.json` (the commit point) is no result.
const UNCOMMITTED: [&str; 5] = [LOG_PART, LOG, BUNDLE_PART, BUNDLE, META_PART];

/// The spool's lock in its root: held by the one gateway serving it, for
/// its whole life ([`Spool::open`]). Not a `<job>.<epoch>` directory: no
/// scan counts it, and no result is ever named so.
pub const SPOOL_LOCK: &str = ".spool.lock";

/// The most the results spool holds (§1.5): past it a result is answered
/// `503 busy` and the node sends it again later.
pub const SPOOL_CAP_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// What storing did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// This request wrote `log` and `meta.json`.
    Written,
    /// The very same result was stored before; nothing was rewritten.
    Same,
}

/// Why a result was not stored.
#[derive(Debug)]
pub enum Refused {
    /// The log is not `log_bytes` long or does not hash to `log_sha256`,
    /// or the bundle is not as `agent_return` says.
    Mismatch,
    /// More than 32 MiB of log, or more than 64 MiB of bundle.
    TooLarge,
    /// Another result for this job and epoch is stored already.
    Conflict,
    /// Underlying filesystem I/O failure while persisting the result.
    Io(io::Error),
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The directory of a job's result at an epoch. `job_id` is a checked path
/// segment (`is_job_id`: no `/`, not `.` or `..`).
pub fn result_dir(root: &Path, job_id: &str, lease_epoch: u64) -> PathBuf {
    root.join(format!("{job_id}.{lease_epoch}"))
}

/// Streams `log_bytes` bytes of `body` into `dir`, then, for an agent's
/// result, the `bundle` (its length and SHA-256), and stores the result
/// (see the module). `meta_line` is the metadata line without its newline.
/// A result stored before is answered first, before any byte is written:
/// the very same line is [`Stored::Same`] without a byte read (its line
/// binds the log's and the bundle's digests, checked when they were
/// stored); another is [`Refused::Conflict`] once its body checks against
/// its own line (read, never written: a body that does not is
/// [`Refused::Mismatch`], the sender's error first). So a retry never
/// writes a second copy.
pub fn store(
    dir: &Path,
    meta_line: &[u8],
    log_bytes: u64,
    log_sha256: &str,
    bundle: Option<(u64, &str)>,
    body: &mut impl Read,
) -> Result<Stored, Refused> {
    match std::fs::read(dir.join(META)) {
        Ok(stored) if stored == meta_line => return Ok(Stored::Same),
        Ok(_) => {
            check(log_bytes, log_sha256, bundle, body)?;
            return Err(Refused::Conflict);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::create_dir_all(dir)?;
    let part = dir.join(LOG_PART);
    let bundle_part = dir.join(BUNDLE_PART);
    let streamed = stream(&part, Limit::ResultLog, log_bytes, log_sha256, body).and_then(|()| {
        bundle.map_or(Ok(()), |(bytes, sha256)| {
            stream(&bundle_part, Limit::ResultBundle, bytes, sha256, body)
        })
    });
    if let Err(error) = streamed {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&bundle_part);
        return Err(error);
    }
    std::fs::rename(&part, dir.join(LOG))?;
    if bundle.is_some() {
        std::fs::rename(&bundle_part, dir.join(BUNDLE))?;
    }
    let meta_part = dir.join(META_PART);
    let mut file = File::create(&meta_part)?;
    file.write_all(meta_line)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&meta_part, dir.join(META))?;
    File::open(dir)?.sync_all()?;
    Ok(Stored::Written)
}

/// `body` read whole and checked against its line (`log_bytes` and
/// `log_sha256`, then `bundle`'s length and SHA-256), never written: a
/// result refused whatever it holds is still the sender's error first when
/// it does not match its own line ([`Refused::Mismatch`]).
pub fn check(
    log_bytes: u64,
    log_sha256: &str,
    bundle: Option<(u64, &str)>,
    body: &mut impl Read,
) -> Result<(), Refused> {
    let sink = &mut io::sink();
    copy_checked(Limit::ResultLog, log_bytes, log_sha256, body, sink)?;
    if let Some((bytes, sha256)) = bundle {
        copy_checked(Limit::ResultBundle, bytes, sha256, body, sink)?;
    }
    Ok(())
}

/// `bytes` bytes of `body` into `part` ([`copy_checked`]), synced.
fn stream(
    part: &Path,
    limit: Limit,
    bytes: u64,
    sha256: &str,
    body: &mut impl Read,
) -> Result<(), Refused> {
    if bytes > limit.bytes() as u64 {
        return Err(Refused::TooLarge);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part)?;
    copy_checked(limit, bytes, sha256, body, &mut file)?;
    file.sync_all()?;
    Ok(())
}

/// `bytes` bytes of `body` into `out`: at most `limit` + 1 bytes read,
/// hashed as written, checked against `bytes` and `sha256`.
fn copy_checked(
    limit: Limit,
    bytes: u64,
    sha256: &str,
    body: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), Refused> {
    let cap = limit.bytes() as u64;
    if bytes > cap {
        return Err(Refused::TooLarge);
    }
    let mut hasher = Sha256::new();
    let mut limited = body.take(bytes.min(cap + 1));
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = match limited.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        total += read as u64;
        if total > cap {
            return Err(Refused::TooLarge);
        }
        hasher.update(&buffer[..read]);
        out.write_all(&buffer[..read])?;
    }
    if total != bytes || hex(&hasher.finalize()) != sha256 {
        return Err(Refused::Mismatch);
    }
    Ok(())
}

/// Removes what [`store`] wrote (the ledger refused the result).
pub fn remove(dir: &Path) {
    for name in [LOG_PART, LOG, BUNDLE_PART, BUNDLE, META_PART, META] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir(dir);
}

/// The bytes under `root` now (none when it does not exist yet): every
/// file of every `<job>.<epoch>/`, but those of a result in `uploading`
/// that its [`Reservation`] counts instead: while it writes the result
/// (`true`), all its [`RESULT_FILES`], parts and renamed alike, so a
/// rename never counts a byte twice; while it only reads a stored one
/// (`false`), its [`UPLOAD_PARTS`]. Any other file, a `.part` of any other
/// name included, counts as what it is: disk. An entry gone since the
/// directory was listed (an upload renamed its part, the integrator
/// reclaimed a result) holds nothing.
fn disk_bytes(root: &Path, uploading: &HashMap<PathBuf, bool>) -> io::Result<u64> {
    let mut total = 0_u64;
    for dir in result_dirs(root)? {
        let owned: &[&str] = match uploading.get(&dir) {
            Some(true) => &RESULT_FILES,
            Some(false) => &UPLOAD_PARTS,
            None => &[],
        };
        for file in files(&dir)? {
            let bytes = entry_bytes(&file.file_name(), owned, || {
                file.metadata()
                    .map(|metadata| metadata.is_file().then_some(metadata.len()))
            })?;
            total = total.saturating_add(bytes);
        }
    }
    Ok(total)
}

/// The bytes the entry `name` counts: none for one of the `owned` names
/// a running upload counts (its length `len` never asked: the upload
/// renames it at any moment), none for what is not a file (`len` answers
/// `None`) or is gone, else its length.
fn entry_bytes(
    name: &std::ffi::OsStr,
    owned: &[&str],
    len: impl FnOnce() -> io::Result<Option<u64>>,
) -> io::Result<u64> {
    if owned.iter().any(|part| name == *part) {
        return Ok(0);
    }
    match len() {
        Ok(len) => Ok(len.unwrap_or(0)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// The `<job>.<epoch>/` directories under `root` (none when it does not
/// exist yet; one gone since it was listed is left out).
fn result_dirs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in files(root)? {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => dirs.push(entry.path()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(dirs)
}

/// The entries of `dir` (none when it does not exist).
fn files(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Removes the [`UPLOAD_PARTS`] of the result in `dir`; one already gone
/// is fine, any other failure is the caller's.
fn remove_parts(dir: &Path) -> io::Result<()> {
    remove_files(dir, &UPLOAD_PARTS)
}

/// Removes the files `names` of `dir`, as [`remove_parts`].
fn remove_files(dir: &Path, names: &[&str]) -> io::Result<()> {
    for name in names {
        if let Err(error) = std::fs::remove_file(dir.join(name))
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    Ok(())
}

/// The results spool under its cap: the bytes the uploads running now
/// have reserved, and which results they are writing.
#[derive(Debug)]
pub struct Spool {
    root: PathBuf,
    cap: u64,
    held: Mutex<Held>,
    /// [`SPOOL_LOCK`], locked: no other gateway sweeps or writes here.
    lock: File,
}

/// What the running uploads hold: their bytes, and each one's directory,
/// `true` when it writes the result there (its bytes are the whole
/// result), `false` when a result is stored there already (none).
#[derive(Debug, Default)]
struct Held {
    reserved: u64,
    uploading: HashMap<PathBuf, bool>,
}

/// A result's upload under the [`Spool`]'s cap, until dropped (stored or
/// not): its bytes reserved, its `.part` files its own, and removed when
/// it ends (an upload that failed or panicked leaves none).
#[derive(Debug)]
pub struct Reservation<'a> {
    spool: &'a Spool,
    dir: PathBuf,
    bytes: u64,
}

impl Spool {
    /// The spool of the results under `root` (made when absent), at most
    /// `cap` bytes, once this process holds `root`'s [`SPOOL_LOCK`]: an
    /// error, nothing touched, while another gateway (or spool) holds it.
    /// Then no upload runs, so every [`UPLOAD_PARTS`] file under `root` is
    /// a leftover of an earlier process (a crash, a failed rename):
    /// removed. One that cannot be is logged and stays counted as disk, as
    /// does any other file.
    pub fn open(root: &Path, cap: u64) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let lock = File::from(rustix::fs::open(
            root.join(SPOOL_LOCK),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        if !lock.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}/{SPOOL_LOCK} is not a regular file", root.display()),
            ));
        }
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "{}/{SPOOL_LOCK} is held by another gateway: its uploads are live",
                        root.display()
                    ),
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        match result_dirs(root) {
            Ok(dirs) => {
                for dir in &dirs {
                    if let Err(error) = remove_parts(dir) {
                        eprintln!(
                            "spawn-node-gateway: results spool sweep {}: {error}",
                            dir.display()
                        );
                    }
                }
            }
            Err(error) => eprintln!("spawn-node-gateway: results spool sweep: {error}"),
        }
        Ok(Self {
            root: root.to_path_buf(),
            cap,
            held: Mutex::new(Held::default()),
            lock,
        })
    }

    /// The bytes the spool counts against its cap now: the disk under its
    /// root and the running uploads' reservations.
    pub fn used(&self) -> io::Result<u64> {
        let held = self.lock();
        Ok(disk_bytes(&self.root, &held.uploading)?.saturating_add(held.reserved))
    }

    /// Reserves `bytes` (a whole result: its metadata line, log and
    /// bundle) for an upload into `dir`; `None` when the disk, the other
    /// uploads' reservations and these bytes would pass the cap, or while
    /// another upload writes `dir`. A result stored before (its
    /// `meta.json` written) needs no new room: [`store`] answers its retry
    /// without writing. Anything else in `dir` (a log an upload left
    /// without its `meta.json`) is no credit: removed first
    /// ([`UNCOMMITTED`]), and [`store`] writes the whole result anew,
    /// every file of it counted once, as these `bytes`, until the upload
    /// ends. A stored result's retry removes only the [`UPLOAD_PARTS`] an
    /// earlier upload left. Since the reservation counts what it removes
    /// from now on, a file that cannot be removed fails it (an error),
    /// never hides its bytes.
    pub fn reserve(&self, dir: &Path, bytes: u64) -> io::Result<Option<Reservation<'_>>> {
        let mut held = self.lock();
        if held.uploading.contains_key(dir) {
            return Ok(None);
        }
        let writing = !dir.join(META).is_file();
        remove_files(dir, if writing { &UNCOMMITTED } else { &UPLOAD_PARTS })?;
        let disk = disk_bytes(&self.root, &held.uploading)?;
        let need = if writing { bytes } else { 0 };
        if disk.saturating_add(held.reserved).saturating_add(need) > self.cap {
            return Ok(None);
        }
        held.reserved += need;
        held.uploading.insert(dir.to_path_buf(), writing);
        Ok(Some(Reservation {
            spool: self,
            dir: dir.to_path_buf(),
            bytes: need,
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        // Explicit `LOCK_UN` releases the open-file-description `flock`
        // immediately so a concurrent subprocess `fork` -> `execve` holding a
        // duplicated CLOEXEC fd cannot keep `.spool.lock` locked after drop.
        let _ = self.lock.unlock();
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut held = self.spool.lock();
        // A part left behind is no longer this upload's: counted as disk,
        // as are the result's files from now on.
        if let Err(error) = remove_parts(&self.dir) {
            eprintln!(
                "spawn-node-gateway: results upload {}: {error}",
                self.dir.display()
            );
        }
        held.reserved = held.reserved.saturating_sub(self.bytes);
        held.uploading.remove(&self.dir);
    }
}

/// The `<job>.<epoch>` results being stored right now: one upload at a
/// time per result.
#[derive(Debug, Default)]
pub struct InFlight {
    names: Mutex<HashSet<String>>,
}

/// Holds a result's name until dropped.
#[derive(Debug)]
pub struct Claim<'a> {
    owner: &'a InFlight,
    name: String,
}

impl InFlight {
    /// The claim on `name`; `None` while another request holds it.
    pub fn claim(&self, name: &str) -> Option<Claim<'_>> {
        let mut names = self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        names.insert(name.to_string()).then(|| Claim {
            owner: self,
            name: name.to_string(),
        })
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.owner
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spawn_node_proto::codec::sha256_hex;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-node-gateway-results-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_log_is_checked_stored_once_and_a_conflict_is_refused() {
        let root = scratch("store");
        let dir = result_dir(&root, "gate-1", 3);
        let log = b"hello log";
        let sha = sha256_hex(log);
        let stored = store(&dir, b"{\"m\":1}", 9, &sha, None, &mut &log[..]).unwrap();
        assert_eq!(stored, Stored::Written);
        assert_eq!(std::fs::read(dir.join(LOG)).unwrap(), log);
        assert_eq!(std::fs::read(dir.join(META)).unwrap(), b"{\"m\":1}");
        assert!(!dir.join(LOG_PART).exists());

        let same = store(&dir, b"{\"m\":1}", 9, &sha, None, &mut &log[..]).unwrap();
        assert_eq!(same, Stored::Same);
        assert!(matches!(
            store(&dir, b"{\"m\":2}", 9, &sha, None, &mut &log[..]),
            Err(Refused::Conflict)
        ));
        assert_eq!(std::fs::read(dir.join(META)).unwrap(), b"{\"m\":1}");

        let other = result_dir(&root, "gate-2", 1);
        assert!(matches!(
            store(&other, b"{}", 9, &"0".repeat(64), None, &mut &log[..]),
            Err(Refused::Mismatch)
        ));
        assert!(matches!(
            store(&other, b"{}", 10, &sha, None, &mut &log[..]),
            Err(Refused::Mismatch)
        ));
        assert!(!other.join(LOG_PART).exists() && !other.join(LOG).exists());
        remove(&dir);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An agent's bundle follows its log: checked against its length and
    /// SHA-256, renamed to `bundle` before `meta.json`; a bad bundle
    /// leaves no file of the result, and the spool counts what it holds.
    #[test]
    fn an_agents_bundle_is_checked_and_stored_before_its_meta() {
        let root = scratch("bundle");
        assert_eq!(disk_bytes(&root, &HashMap::new()).unwrap(), 0);
        let dir = result_dir(&root, "agent-1", 2);
        let (log, bundle) = (b"agent log".as_slice(), b"PACK bundle bytes".as_slice());
        let body = [log, bundle].concat();
        let (log_sha, bundle_sha) = (sha256_hex(log), sha256_hex(bundle));
        let stored = store(
            &dir,
            b"{\"m\":1}",
            log.len() as u64,
            &log_sha,
            Some((bundle.len() as u64, &bundle_sha)),
            &mut &body[..],
        )
        .unwrap();
        assert_eq!(stored, Stored::Written);
        assert_eq!(std::fs::read(dir.join(LOG)).unwrap(), log);
        assert_eq!(std::fs::read(dir.join(BUNDLE)).unwrap(), bundle);
        assert!(!dir.join(BUNDLE_PART).exists());
        assert_eq!(
            disk_bytes(&root, &HashMap::new()).unwrap(),
            (log.len() + bundle.len() + 7) as u64
        );

        let other = result_dir(&root, "agent-2", 1);
        for (bytes, sha) in [
            (bundle.len() as u64, "0".repeat(64)),
            (bundle.len() as u64 + 1, bundle_sha.clone()),
            (bundle.len() as u64 - 1, bundle_sha.clone()),
        ] {
            assert!(matches!(
                store(
                    &other,
                    b"{}",
                    log.len() as u64,
                    &log_sha,
                    Some((bytes, &sha)),
                    &mut &body[..]
                ),
                Err(Refused::Mismatch)
            ));
            assert!(!other.join(BUNDLE_PART).exists() && !other.join(BUNDLE).exists());
            assert!(!other.join(LOG_PART).exists() && !other.join(META).exists());
        }
        assert!(matches!(
            store(
                &other,
                b"{}",
                log.len() as u64,
                &log_sha,
                Some((Limit::ResultBundle.bytes() as u64 + 1, &bundle_sha)),
                &mut &body[..]
            ),
            Err(Refused::TooLarge)
        ));
        remove(&dir);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A body that must not be read: any read is an error.
    struct Unread;

    impl Read for Unread {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("the body of a stored result was read"))
        }
    }

    /// Uploads running at once reserve under one cap, metadata line
    /// included, one upload per result; a reservation is given back when
    /// dropped.
    #[test]
    fn concurrent_uploads_share_the_spool_cap() {
        let root = scratch("spool");
        let spool = Spool::open(&root, 100).unwrap();
        let (a, b) = (
            result_dir(&root, "agent-a", 1),
            result_dir(&root, "agent-b", 1),
        );
        let first = spool.reserve(&a, 60).unwrap().expect("room for a");
        assert!(spool.reserve(&b, 41).unwrap().is_none(), "60 + 41 > 100");
        assert!(
            spool.reserve(&a, 1).unwrap().is_none(),
            "a is being written"
        );
        let second = spool.reserve(&b, 40).unwrap().expect("room for b");
        assert_eq!(spool.used().unwrap(), 100);
        drop(second);
        assert_eq!(spool.used().unwrap(), 60);
        // Eight uploads at once, each holding its reservation until all
        // have asked: exactly the four that fit the 40 bytes left get one.
        let barrier = std::sync::Barrier::new(8);
        let fitted = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8_u64)
                .map(|n| {
                    let (spool, root, barrier) = (&spool, &root, &barrier);
                    scope.spawn(move || {
                        let held = spool.reserve(&result_dir(root, "agent-t", n), 10).unwrap();
                        barrier.wait();
                        held.is_some()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|fitted| *fitted)
                .count()
        });
        assert_eq!(fitted, 4);
        assert_eq!(spool.used().unwrap(), 60, "all given back");
        drop(first);
        assert_eq!(spool.used().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A retry of a stored result, at the cap, needs no room and writes
    /// nothing: the same line is answered before a byte of its body is
    /// read. Another line is refused once its body checks (a body that
    /// does not is the sender's error first), read but never written.
    #[test]
    fn a_retry_at_the_cap_writes_nothing_and_a_conflict_checks_its_body() {
        let root = scratch("spool-retry");
        let spool = Spool::open(&root, 100).unwrap();
        let a = result_dir(&root, "agent-a", 1);
        let log = b"hello log";
        let meta = b"{\"m\":1}";
        let sha = sha256_hex(log);
        let stored_len = (log.len() + meta.len()) as u64;
        {
            let _upload = spool.reserve(&a, stored_len).unwrap().expect("room");
            let written = store(&a, meta, 9, &sha, None, &mut &log[..]).unwrap();
            assert_eq!(written, Stored::Written);
        }
        assert_eq!(spool.used().unwrap(), stored_len);
        let b = result_dir(&root, "agent-b", 1);
        let filler = spool
            .reserve(&b, 100 - stored_len)
            .unwrap()
            .expect("the rest");
        let c = result_dir(&root, "agent-c", 1);
        assert!(spool.reserve(&c, 1).unwrap().is_none(), "full");

        let retry = spool
            .reserve(&a, stored_len)
            .unwrap()
            .expect("no room needed");
        let same = store(&a, meta, 9, &sha, None, &mut Unread).unwrap();
        assert_eq!(same, Stored::Same);
        let other = b"{\"m\":2}";
        assert!(matches!(
            store(&a, other, 9, &sha, None, &mut &log[..]),
            Err(Refused::Conflict)
        ));
        assert!(matches!(
            store(&a, other, 9, &sha, None, &mut &b"hello lag"[..]),
            Err(Refused::Mismatch)
        ));
        assert!(!a.join(LOG_PART).exists() && !a.join(BUNDLE_PART).exists());
        assert_eq!(std::fs::read(a.join(META)).unwrap(), meta);
        assert_eq!(std::fs::read(a.join(LOG)).unwrap(), log);
        drop(retry);
        drop(filler);
        assert_eq!(spool.used().unwrap(), stored_len);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The `.part` files an earlier process left are swept when the spool
    /// opens; one no upload owns (a failed rename) counts against the cap
    /// as the disk it is; an upload's own counts once, as its reservation,
    /// and is removed when the upload ends.
    #[test]
    fn leftover_parts_are_swept_at_open_and_an_unowned_part_counts() {
        let root = scratch("spool-parts");
        let old = result_dir(&root, "agent-old", 1);
        std::fs::create_dir_all(&old).unwrap();
        for name in [LOG_PART, BUNDLE_PART, META_PART] {
            std::fs::write(old.join(name), [0_u8; 30]).unwrap();
        }
        std::fs::write(old.join(LOG), b"stale").unwrap();
        let spool = Spool::open(&root, 100).unwrap();
        for name in [LOG_PART, BUNDLE_PART, META_PART] {
            assert!(!old.join(name).exists(), "{name} swept");
        }
        assert_eq!(spool.used().unwrap(), 5, "the stale log stays, counted");

        let orphan = result_dir(&root, "agent-orphan", 1);
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join(LOG_PART), [0_u8; 60]).unwrap();
        assert_eq!(spool.used().unwrap(), 65);
        let fresh = result_dir(&root, "agent-fresh", 1);
        assert!(
            spool.reserve(&fresh, 36).unwrap().is_none(),
            "65 + 36 > 100"
        );
        // A log left without its `meta.json` is no credit to its result:
        // an upload writing it anew removes it and is charged in full.
        let rewrite = spool.reserve(&old, 36).unwrap().expect("60 + 36 fit");
        assert!(!old.join(LOG).exists(), "the uncommitted log removed");
        assert_eq!(spool.used().unwrap(), 96, "the orphan part and all 36");
        drop(rewrite);
        assert_eq!(spool.used().unwrap(), 60);

        let upload = spool.reserve(&fresh, 35).unwrap().expect("room");
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(fresh.join(LOG_PART), [0_u8; 20]).unwrap();
        assert_eq!(spool.used().unwrap(), 95, "its part counted once");
        drop(upload);
        assert!(!fresh.join(LOG_PART).exists(), "removed with its upload");
        assert_eq!(spool.used().unwrap(), 60);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An upload writing a result counts it once, as its reservation, from
    /// its parts through their renames and the ledger's answer: never the
    /// renamed files beside it. Once it ends, the files count as disk.
    #[test]
    fn a_renamed_result_counts_once_while_its_upload_runs() {
        let root = scratch("spool-renamed");
        let a = result_dir(&root, "agent-a", 1);
        let (log, bundle) = (b"agent log".as_slice(), b"PACK bundle bytes".as_slice());
        let meta = b"{\"m\":1}";
        let whole = (log.len() + bundle.len() + meta.len()) as u64;
        let spool = Spool::open(&root, 2 * whole).unwrap();
        let upload = spool.reserve(&a, whole).unwrap().expect("room");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("orphan.part"), [0_u8; 3]).unwrap();
        let body = [log, bundle].concat();
        let stored = store(
            &a,
            meta,
            log.len() as u64,
            &sha256_hex(log),
            Some((bundle.len() as u64, &sha256_hex(bundle))),
            &mut &body[..],
        )
        .unwrap();
        assert_eq!(stored, Stored::Written);
        assert!(a.join(LOG).exists() && a.join(BUNDLE).exists() && a.join(META).exists());
        assert_eq!(
            spool.used().unwrap(),
            whole + 3,
            "renamed, still counted once"
        );
        // Another upload that fits beside it: the cap less this one and the
        // orphan part.
        let b = result_dir(&root, "agent-b", 1);
        assert!(
            spool.reserve(&b, whole - 2).unwrap().is_none(),
            "past the cap"
        );
        let other = spool
            .reserve(&b, whole - 3)
            .unwrap()
            .expect("fits beside it");
        drop(other);
        drop(upload);
        assert_eq!(spool.used().unwrap(), whole + 3, "now on disk");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A reservation hides only its own [`UPLOAD_PARTS`]: any other file
    /// of its directory, a stray `.part` included, counts against the cap
    /// while the upload runs.
    #[test]
    fn a_stray_part_counts_while_its_directory_is_reserved() {
        let root = scratch("spool-stray");
        let spool = Spool::open(&root, 100).unwrap();
        let a = result_dir(&root, "agent-a", 1);
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("orphan.part"), [0_u8; 30]).unwrap();
        let upload = spool.reserve(&a, 50).unwrap().expect("30 + 50 fit");
        assert_eq!(
            spool.used().unwrap(),
            80,
            "the stray part and the reservation"
        );
        std::fs::write(a.join(LOG_PART), [0_u8; 20]).unwrap();
        assert_eq!(
            spool.used().unwrap(),
            80,
            "its own part is the reservation's"
        );
        let b = result_dir(&root, "agent-b", 1);
        assert!(spool.reserve(&b, 21).unwrap().is_none(), "80 + 21 > 100");
        drop(upload);
        assert!(a.join("orphan.part").exists(), "not an upload's to remove");
        assert_eq!(spool.used().unwrap(), 30);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A reservation removes the [`UPLOAD_PARTS`] an earlier upload of its
    /// directory left; one it cannot remove fails it, so no bytes are
    /// hidden and the directory is not taken.
    #[test]
    fn a_reservation_removes_stale_parts_or_fails_closed() {
        let root = scratch("spool-stale");
        let spool = Spool::open(&root, 100).unwrap();
        let a = result_dir(&root, "agent-a", 1);
        std::fs::create_dir_all(&a).unwrap();
        for name in UPLOAD_PARTS {
            std::fs::write(a.join(name), [0_u8; 10]).unwrap();
        }
        let upload = spool.reserve(&a, 40).unwrap().expect("room");
        for name in UPLOAD_PARTS {
            assert!(!a.join(name).exists(), "{name} removed");
        }
        assert_eq!(spool.used().unwrap(), 40);
        drop(upload);

        // A `log.part` that is a directory cannot be unlinked.
        std::fs::create_dir_all(a.join(LOG_PART).join("x")).unwrap();
        assert!(spool.reserve(&a, 40).is_err(), "fails closed");
        assert_eq!(spool.used().unwrap(), 0, "nothing reserved");
        std::fs::remove_dir_all(a.join(LOG_PART)).unwrap();
        let again = spool.reserve(&a, 40).unwrap();
        assert!(again.is_some(), "the directory was never taken");
        drop(again);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An upload's own part is skipped before its length is asked (the
    /// upload may rename it at any moment); an entry gone since the listing
    /// holds nothing; any other failure is the scan's.
    #[test]
    fn owned_parts_are_never_read_and_vanished_entries_hold_nothing() {
        use std::ffi::OsStr;
        let unread = || -> io::Result<Option<u64>> { panic!("an owned part was read") };
        for part in UPLOAD_PARTS {
            assert_eq!(
                entry_bytes(OsStr::new(part), &UPLOAD_PARTS, unread).unwrap(),
                0
            );
        }
        for name in RESULT_FILES {
            assert_eq!(
                entry_bytes(OsStr::new(name), &RESULT_FILES, unread).unwrap(),
                0
            );
        }
        let gone = || Err(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(entry_bytes(OsStr::new(LOG_PART), &[], gone).unwrap(), 0);
        assert_eq!(
            entry_bytes(OsStr::new("orphan.part"), &UPLOAD_PARTS, gone).unwrap(),
            0
        );
        assert_eq!(
            entry_bytes(OsStr::new("orphan.part"), &UPLOAD_PARTS, || Ok(Some(7))).unwrap(),
            7,
            "not an upload's own"
        );
        assert_eq!(entry_bytes(OsStr::new(LOG), &[], || Ok(None)).unwrap(), 0);
        let denied = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(entry_bytes(OsStr::new(LOG), &[], denied).is_err());

        // A result reclaimed between scans: the spool reads on.
        let root = scratch("spool-vanish");
        let spool = Spool::open(&root, 100).unwrap();
        let gone_dir = result_dir(&root, "agent-gone", 1);
        std::fs::create_dir_all(&gone_dir).unwrap();
        std::fs::write(gone_dir.join(LOG), [0_u8; 10]).unwrap();
        assert_eq!(spool.used().unwrap(), 10);
        remove(&gone_dir);
        let a = result_dir(&root, "agent-a", 1);
        let upload = spool.reserve(&a, 40).unwrap().expect("room");
        assert_eq!(spool.used().unwrap(), 40);
        drop(upload);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The spool's root is one gateway's: while a first spool holds it
    /// with an upload's part live, a second open (another gateway over the
    /// same directory) fails and unlinks nothing; once the first is gone,
    /// the second takes it and sweeps what was left.
    #[test]
    fn a_second_spool_over_a_held_root_fails_and_sweeps_nothing() {
        let root = scratch("spool-lock");
        let first = Spool::open(&root, 100).unwrap();
        let a = result_dir(&root, "agent-a", 1);
        let upload = first.reserve(&a, 40).unwrap().expect("room");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join(LOG_PART), [0_u8; 20]).unwrap();
        let second = Spool::open(&root, 100);
        assert_eq!(
            second.as_ref().map(|_| ()).map_err(io::Error::kind),
            Err(io::ErrorKind::WouldBlock)
        );
        assert!(a.join(LOG_PART).exists(), "the live part is untouched");
        assert_eq!(first.used().unwrap(), 40, "the lock file counts nothing");
        drop(second);
        // The first gateway gone with its part left (a crash): the next
        // one's sweep removes it.
        std::mem::forget(upload);
        drop(first);
        let next = Spool::open(&root, 100).unwrap();
        assert!(!a.join(LOG_PART).exists(), "swept once the root is free");
        assert_eq!(next.used().unwrap(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn one_upload_per_result_at_a_time() {
        let in_flight = InFlight::default();
        let claim = in_flight.claim("a.1").unwrap();
        assert!(in_flight.claim("a.1").is_none());
        assert!(in_flight.claim("a.2").is_some());
        drop(claim);
        assert!(in_flight.claim("a.1").is_some());
    }
}
