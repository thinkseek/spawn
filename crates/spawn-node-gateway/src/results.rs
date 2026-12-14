//! Job result file storage (`log`, `bundle`, `meta.json`) under a bounded,
//! exclusively-locked spool directory.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustix::fs::{Mode, OFlags};
use sha2::{Digest as _, Sha256};
use spawn_node_proto::Limit;
use spawn_node_proto::codec::hex;

/// Finalized log filename.
pub const LOG: &str = "log";
/// In-flight streaming log filename.
pub const LOG_PART: &str = "log.part";
/// Finalized git bundle filename.
pub const BUNDLE: &str = "bundle";
/// In-flight streaming bundle filename.
pub const BUNDLE_PART: &str = "bundle.part";
/// Finalized result metadata commit point.
pub const META: &str = "meta.json";
const META_PART: &str = "meta.json.part";
const UPLOAD_PARTS: [&str; 3] = [LOG_PART, BUNDLE_PART, META_PART];
const RESULT_FILES: [&str; 6] = [LOG_PART, LOG, BUNDLE_PART, BUNDLE, META_PART, META];
const UNCOMMITTED: [&str; 5] = [LOG_PART, LOG, BUNDLE_PART, BUNDLE, META_PART];
/// Exclusive gateway spool lock filename.
pub const SPOOL_LOCK: &str = ".spool.lock";
/// Default maximum results spool capacity (4 GiB).
pub const SPOOL_CAP_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Outcome of storing a job result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// Newly written to disk.
    Written,
    /// Identical `meta.json` already stored; nothing rewritten.
    Same,
}

/// Refusal reason when storing or checking a result body.
#[derive(Debug)]
pub enum Refused {
    /// Length or SHA-256 did not match the metadata line.
    Mismatch,
    /// Exceeded log or bundle size limit.
    TooLarge,
    /// A different result for `(job_id, lease_epoch)` is already stored.
    Conflict,
    /// Filesystem I/O error.
    Io(io::Error),
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Directory path `<root>/<job_id>.<lease_epoch>`.
pub fn result_dir(root: &Path, job_id: &str, lease_epoch: u64) -> PathBuf {
    root.join(format!("{job_id}.{lease_epoch}"))
}

/// Streams and verifies `log`, optional `bundle`, and atomic `meta.json` commit point.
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
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    std::fs::create_dir_all(dir)?;
    let (part, bundle_part) = (dir.join(LOG_PART), dir.join(BUNDLE_PART));
    let streamed = stream(&part, Limit::ResultLog, log_bytes, log_sha256, body).and_then(|()| {
        bundle.map_or(Ok(()), |(b, sha)| {
            stream(&bundle_part, Limit::ResultBundle, b, sha, body)
        })
    });
    if let Err(err) = streamed {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&bundle_part);
        return Err(err);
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

/// Reads and verifies `body` against log/bundle lengths and SHA-256 without writing to disk.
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
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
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

/// Removes all files written by [`store`] and the result directory.
pub fn remove(dir: &Path) {
    for name in RESULT_FILES {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir(dir);
}

fn disk_bytes(root: &Path, uploading: &HashMap<PathBuf, bool>) -> io::Result<u64> {
    let mut total = 0_u64;
    for dir in result_dirs(root)? {
        let owned: &[&str] = match uploading.get(&dir) {
            Some(true) => &RESULT_FILES,
            Some(false) => &UPLOAD_PARTS,
            None => &[],
        };
        for file in files(&dir)? {
            if owned.iter().any(|p| file.file_name() == *p) {
                continue;
            }
            let bytes = match file.metadata() {
                Ok(m) if m.is_file() => m.len(),
                Ok(_) => 0,
                Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e),
            };
            total = total.saturating_add(bytes);
        }
    }
    Ok(total)
}

fn result_dirs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in files(root)? {
        match entry.file_type() {
            Ok(k) if k.is_dir() => dirs.push(entry.path()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(dirs)
}

fn files(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn remove_files(dir: &Path, names: &[&str]) -> io::Result<()> {
    for name in names {
        if let Err(err) = std::fs::remove_file(dir.join(name))
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
    }
    Ok(())
}

/// Exclusively locked, capacity-bounded results spool.
#[derive(Debug)]
pub struct Spool {
    root: PathBuf,
    cap: u64,
    held: Mutex<Held>,
    lock: File,
}

#[derive(Debug, Default)]
struct Held {
    reserved: u64,
    uploading: HashMap<PathBuf, bool>,
}

/// Active upload reservation against a [`Spool`]; releases and cleans `.part` files on drop.
#[derive(Debug)]
pub struct Reservation<'a> {
    spool: &'a Spool,
    dir: PathBuf,
    bytes: u64,
}

pub(crate) fn lock_regular_file(file: File, label: &str, held_msg: &str) -> io::Result<File> {
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} is not a regular file"),
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(io::Error::new(io::ErrorKind::WouldBlock, held_msg))
        }
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

impl Spool {
    /// Opens `root`, acquires exclusive `.spool.lock`, and sweeps leftover `.part` files.
    pub fn open(root: &Path, cap: u64) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let label = format!("{}/{SPOOL_LOCK}", root.display());
        let lock = lock_regular_file(
            File::from(rustix::fs::open(
                root.join(SPOOL_LOCK),
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?),
            &label,
            &format!("{label} is held by another gateway: its uploads are live"),
        )?;
        match result_dirs(root) {
            Ok(dirs) => {
                for dir in &dirs {
                    if let Err(err) = remove_files(dir, &UPLOAD_PARTS) {
                        eprintln!(
                            "spawn-node-gateway: results spool sweep {}: {err}",
                            dir.display()
                        );
                    }
                }
            }
            Err(err) => eprintln!("spawn-node-gateway: results spool sweep: {err}"),
        }
        Ok(Self {
            root: root.to_path_buf(),
            cap,
            held: Mutex::new(Held::default()),
            lock,
        })
    }

    /// Bytes currently counted against the spool cap (disk + reservations).
    pub fn used(&self) -> io::Result<u64> {
        let held = crate::lock(&self.held);
        Ok(disk_bytes(&self.root, &held.uploading)?.saturating_add(held.reserved))
    }

    /// Reserves `bytes` for uploading into `dir`, returning `None` if busy or full.
    pub fn reserve(&self, dir: &Path, bytes: u64) -> io::Result<Option<Reservation<'_>>> {
        let mut held = crate::lock(&self.held);
        if held.uploading.contains_key(dir) {
            return Ok(None);
        }
        let writing = !dir.join(META).is_file();
        remove_files(dir, if writing { &UNCOMMITTED } else { &UPLOAD_PARTS })?;
        let need = if writing { bytes } else { 0 };
        if disk_bytes(&self.root, &held.uploading)?
            .saturating_add(held.reserved)
            .saturating_add(need)
            > self.cap
        {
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
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut held = crate::lock(&self.spool.held);
        if let Err(err) = remove_files(&self.dir, &UPLOAD_PARTS) {
            eprintln!(
                "spawn-node-gateway: results upload {}: {err}",
                self.dir.display()
            );
        }
        held.reserved = held.reserved.saturating_sub(self.bytes);
        held.uploading.remove(&self.dir);
    }
}

/// Tracks `<job>.<epoch>` results currently being uploaded or deleted.
#[derive(Debug, Default)]
pub struct InFlight {
    names: Mutex<HashSet<String>>,
}

/// RAII claim over one result name.
#[derive(Debug)]
pub struct Claim<'a> {
    owner: &'a InFlight,
    name: String,
}

impl InFlight {
    /// Claims `name` exclusively, or returns `None` while already held.
    pub fn claim(&self, name: &str) -> Option<Claim<'_>> {
        crate::lock(&self.names)
            .insert(name.to_string())
            .then(|| Claim {
                owner: self,
                name: name.to_string(),
            })
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        crate::lock(&self.owner.names).remove(&self.name);
    }
}
