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

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
/// A result stored before is answered first, before any byte is read or
/// written: the very same line is [`Stored::Same`] (its line binds the
/// log's and the bundle's digests, checked when they were stored), any
/// other [`Refused::Conflict`]; so a retry never writes a second copy.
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
        Ok(_) => return Err(Refused::Conflict),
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

/// `bytes` bytes of `body` into `part`: at most `limit` + 1 bytes read,
/// hashed as written, checked against `bytes` and `sha256`.
fn stream(
    part: &Path,
    limit: Limit,
    bytes: u64,
    sha256: &str,
    body: &mut impl Read,
) -> Result<(), Refused> {
    let cap = limit.bytes() as u64;
    if bytes > cap {
        return Err(Refused::TooLarge);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part)?;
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
        file.write_all(&buffer[..read])?;
    }
    if total != bytes || hex(&hasher.finalize()) != sha256 {
        return Err(Refused::Mismatch);
    }
    file.sync_all()?;
    Ok(())
}

/// Removes what [`store`] wrote (the ledger refused the result).
pub fn remove(dir: &Path) {
    for name in [LOG_PART, LOG, BUNDLE_PART, BUNDLE, META_PART, META] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir(dir);
}

/// The bytes the spool's stored results hold now: every whole file of
/// every `<job>.<epoch>/` under `root` (none when it does not exist yet).
/// A `.part` file is an upload still running, which its [`Reservation`]
/// counts instead.
pub fn spool_bytes(root: &Path) -> io::Result<u64> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut total = 0_u64;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            total = total.saturating_add(result_bytes(&entry.path())?);
        }
    }
    Ok(total)
}

/// The bytes of one result's whole files (0 when `dir` does not exist).
fn result_bytes(dir: &Path) -> io::Result<u64> {
    let files = match std::fs::read_dir(dir) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut total = 0_u64;
    for file in files {
        let file = file?;
        let metadata = file.metadata()?;
        if metadata.is_file() && !file.file_name().to_string_lossy().ends_with(".part") {
            total = total.saturating_add(metadata.len());
        }
    }
    Ok(total)
}

/// The results spool's cap and the bytes the uploads running now have
/// reserved under it.
#[derive(Debug)]
pub struct Spool {
    cap: u64,
    reserved: Mutex<u64>,
}

/// Bytes reserved in the [`Spool`] until dropped (stored or not).
#[derive(Debug)]
pub struct Reservation<'a> {
    spool: &'a Spool,
    bytes: u64,
}

impl Default for Spool {
    fn default() -> Self {
        Self::new(SPOOL_CAP_BYTES)
    }
}

impl Spool {
    /// A spool of at most `cap` bytes.
    pub fn new(cap: u64) -> Self {
        Self {
            cap,
            reserved: Mutex::new(0),
        }
    }

    /// Reserves `bytes` (a whole result: its metadata line, log and
    /// bundle) for an upload into `dir` under `root`; `None` when the
    /// stored results, the other uploads' reservations and these bytes
    /// would pass the cap. A result stored before (its `meta.json`
    /// written) needs no new room: [`store`] answers its retry without
    /// writing. Anything else in `dir` (a log an upload left without its
    /// `meta.json`) is no credit: [`store`] writes the whole result anew.
    pub fn reserve(
        &self,
        root: &Path,
        dir: &Path,
        bytes: u64,
    ) -> io::Result<Option<Reservation<'_>>> {
        let mut reserved = self
            .reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stored = spool_bytes(root)?;
        let need = if dir.join(META).is_file() { 0 } else { bytes };
        if stored.saturating_add(*reserved).saturating_add(need) > self.cap {
            return Ok(None);
        }
        *reserved += need;
        Ok(Some(Reservation {
            spool: self,
            bytes: need,
        }))
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut reserved = self
            .spool
            .reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *reserved = reserved.saturating_sub(self.bytes);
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
        assert_eq!(spool_bytes(&root).unwrap(), 0);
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
            spool_bytes(&root).unwrap(),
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
    /// included; a reservation is given back when dropped; a retry of a
    /// stored result needs no room and [`store`] answers it without
    /// writing (or reading) a byte, so a near-full spool still takes it.
    #[test]
    fn concurrent_uploads_share_the_spool_cap_and_a_retry_is_credited() {
        let root = scratch("spool");
        let spool = Spool::new(100);
        let (a, b) = (
            result_dir(&root, "agent-a", 1),
            result_dir(&root, "agent-b", 1),
        );
        let first = spool.reserve(&root, &a, 60).unwrap().expect("room for a");
        assert!(
            spool.reserve(&root, &b, 41).unwrap().is_none(),
            "60 + 41 > 100"
        );
        let second = spool.reserve(&root, &b, 40).unwrap().expect("room for b");
        assert!(spool.reserve(&root, &b, 1).unwrap().is_none(), "full");
        drop(second);
        assert!(
            spool.reserve(&root, &b, 40).unwrap().is_some(),
            "given back"
        );
        // Eight uploads at once, each holding its reservation until all
        // have asked: exactly the four that fit the 40 bytes left get one.
        let barrier = std::sync::Barrier::new(8);
        let fitted = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8_u64)
                .map(|n| {
                    let (spool, root, barrier) = (&spool, &root, &barrier);
                    scope.spawn(move || {
                        let dir = result_dir(root, "agent-t", n);
                        let held = spool.reserve(root, &dir, 10).unwrap();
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
        assert!(
            spool.reserve(&root, &b, 40).unwrap().is_some(),
            "all given back"
        );
        drop(first);

        // A stored result of 9 + 7 bytes, the spool then nearly full.
        let log = b"hello log";
        let meta = b"{\"m\":1}";
        let sha = sha256_hex(log);
        let stored_len = (log.len() + meta.len()) as u64;
        assert_eq!(
            store(&a, meta, 9, &sha, None, &mut &log[..]).unwrap(),
            Stored::Written
        );
        assert_eq!(spool_bytes(&root).unwrap(), stored_len);
        let filler = spool
            .reserve(&root, &b, 100 - stored_len)
            .unwrap()
            .expect("the rest");
        assert!(spool.reserve(&root, &b, 1).unwrap().is_none());
        // Its retry, at the cap, needs nothing new and writes nothing: the
        // same line is answered before a byte of the body is read, another
        // refused alike.
        let retry = spool.reserve(&root, &a, stored_len).unwrap();
        assert!(retry.is_some());
        assert_eq!(
            store(&a, meta, 9, &sha, None, &mut Unread).unwrap(),
            Stored::Same
        );
        assert!(matches!(
            store(&a, b"{\"m\":2}", 9, &sha, None, &mut Unread),
            Err(Refused::Conflict)
        ));
        assert!(!a.join(LOG_PART).exists() && !a.join(BUNDLE_PART).exists());
        assert_eq!(spool_bytes(&root).unwrap(), stored_len);
        drop(retry);
        // A log an upload left without its `meta.json` is no credit: the
        // next upload there writes the whole result again.
        let left = result_dir(&root, "agent-c", 1);
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join(LOG), b"stale").unwrap();
        drop(filler);
        let room = 100 - spool_bytes(&root).unwrap();
        assert!(spool.reserve(&root, &left, room + 1).unwrap().is_none());
        assert!(spool.reserve(&root, &left, room).unwrap().is_some());
        // A `.part` of a running upload is its reservation's, not stored.
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join(LOG_PART), [0_u8; 50]).unwrap();
        assert_eq!(spool_bytes(&root).unwrap(), stored_len + 5);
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
