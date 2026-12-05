//! Append-only durability journal (`<cas_root>/refs.journal`) for D6 ref
//! transitions (`#113` Fine Item 7.2).
//!
//! Each PostgreSQL ref commit (`spawn_ref_cas` / `spawn_ref_land_main`) locks
//! `refs.journal` exclusively, heals any unterminated trailing crash fragment
//! back to the last committed newline boundary, and appends one JSON line
//! opened with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` followed by `sync_all()`
//! (`fsync`) so PG backup restore windows can fast-forward reconcile recent
//! ref moves.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::store::open_nofollow;
use crate::{CasError, Digest, GitOid, Store};

/// File name of the CAS root ref durability journal.
pub(crate) const REFS_JOURNAL: &str = "refs.journal";

/// One committed ref transition recorded in `refs.journal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    /// Monotonic `spawn_ref_log.seq` assigned by PostgreSQL (`>= 1`).
    pub seq: u64,
    /// Project name.
    pub project: String,
    /// Reference name (e.g. `main`, `branch/foo`, `wip/foo`).
    pub name: String,
    /// Reference kind (`main`, `branch`, `wip`, `tag`).
    pub kind: String,
    /// Previous snapshot (`None` when the ref was newly created).
    pub old_snapshot: Option<Digest>,
    /// New snapshot (`sha256:<64 hex>`).
    pub new_snapshot: Digest,
    /// Deterministic 40-hex projected Git commit OID of `new_snapshot`.
    pub git_oid: GitOid,
    /// Transition timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
}

fn validate_entry(entry: &JournalEntry) -> Result<(), CasError> {
    if entry.seq == 0 {
        return Err(CasError::BadFormat("journal entry seq must be >= 1"));
    }
    if entry.project.trim().is_empty() || entry.name.trim().is_empty() {
        return Err(CasError::BadFormat(
            "journal entry project and name must be non-empty",
        ));
    }
    if !matches!(entry.kind.as_str(), "main" | "branch" | "wip" | "tag") {
        return Err(CasError::BadFormat("invalid journal entry ref kind"));
    }
    Ok(())
}

const TAIL_SCAN_CHUNK: usize = 8192;
const TAIL_SCAN_CHUNK_U64: u64 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailState {
    /// File is empty or ends cleanly with `b'\n'`; ready to append at `eof`.
    Clean { eof: u64 },
    /// File ends with an unterminated trailing fragment starting at `valid_end`.
    TornTail { valid_end: u64 },
}

fn find_last_committed_end(file: &mut fs::File, file_len: u64) -> io::Result<u64> {
    let mut buf = [0_u8; TAIL_SCAN_CHUNK];
    let mut cursor = file_len;
    while cursor > 0 {
        let step_u64 = cursor.min(TAIL_SCAN_CHUNK_U64);
        let step = usize::try_from(step_u64).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "journal chunk size overflow")
        })?;
        let start = cursor - step_u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..step])?;
        if let Some(rel) = buf[..step].iter().rposition(|&b| b == b'\n') {
            let rel_u64 = u64::try_from(rel).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "journal offset overflow")
            })?;
            return Ok(start + rel_u64 + 1);
        }
        cursor = start;
    }
    Ok(0)
}

fn inspect_tail(file: &mut fs::File, file_len: u64) -> io::Result<TailState> {
    if file_len == 0 {
        return Ok(TailState::Clean { eof: 0 });
    }
    let mut last = [0_u8; 1];
    file.seek(SeekFrom::Start(file_len - 1))?;
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(TailState::Clean { eof: file_len });
    }
    let valid_end = find_last_committed_end(file, file_len)?;
    Ok(TailState::TornTail { valid_end })
}

fn heal_torn_tail_and_seek(file: &mut fs::File, file_len: u64) -> io::Result<()> {
    match inspect_tail(file, file_len)? {
        TailState::Clean { eof } => {
            file.seek(SeekFrom::Start(eof))?;
        }
        TailState::TornTail { valid_end } => {
            file.set_len(valid_end)?;
            file.sync_all()?;
            file.seek(SeekFrom::Start(valid_end))?;
        }
    }
    Ok(())
}

/// Crash-safe reader and `flock`-serialized writer (`O_NOFOLLOW`) for `refs.journal`.
#[derive(Debug, Clone)]
pub struct RefJournal {
    path: PathBuf,
}

impl RefJournal {
    /// Handle for the journal file at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path to `refs.journal`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acquire an exclusive `flock` on `refs.journal`, truncate any
    /// unterminated torn trailing fragment back to the last committed newline
    /// boundary (and `sync_all()`), then append one committed entry and
    /// `sync_all()`.
    pub fn append(&self, entry: &JournalEntry) -> Result<(), CasError> {
        validate_entry(entry)?;
        let mut line = serde_json::to_string(entry)
            .map_err(|_| CasError::BadFormat("failed to serialize journal entry"))?;
        line.push('\n');

        let existed = match fs::symlink_metadata(&self.path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(CasError::NotPlain(self.path.clone()));
                }
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };

        let mut file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.path)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    CasError::NotPlain(self.path.clone())
                } else {
                    error.into()
                }
            })?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(CasError::NotPlain(self.path.clone()));
        }
        if meta.permissions().mode() & 0o777 != 0o600 {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }

        // Hold exclusive flock across tail inspection, torn-tail truncation, and write
        // so concurrent writers/readers never interleave with healing or partial lines.
        file.lock()?;
        let file_len = file.metadata()?.len();
        heal_torn_tail_and_seek(&mut file, file_len)?;

        file.write_all(line.as_bytes())?;
        file.sync_all()?;

        if !existed
            && let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            open_nofollow(parent)?.sync_all()?;
        }
        Ok(())
    }
}

const LATEST_SEQ_CACHE_MAX_ENTRIES: usize = 512;

#[derive(Debug, Clone, Copy)]
struct ValidatedPrefix {
    dev: u64,
    ino: u64,
    valid_end: u64,
    max_seq: u64,
}

static LATEST_SEQ_CACHE: OnceLock<Mutex<HashMap<PathBuf, ValidatedPrefix>>> = OnceLock::new();

fn latest_seq_cache() -> &'static Mutex<HashMap<PathBuf, ValidatedPrefix>> {
    LATEST_SEQ_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn store_latest_seq_cache(path: &Path, entry: ValidatedPrefix) {
    let mut cache = latest_seq_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.contains_key(path) && cache.len() >= LATEST_SEQ_CACHE_MAX_ENTRIES {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), entry);
}

fn open_journal_for_read(path: &Path) -> Result<Option<fs::File>, CasError> {
    let file = match open_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(CasError::NotPlain(path.to_path_buf()));
        }
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(CasError::NotPlain(path.to_path_buf()));
    }
    file.lock_shared()?;
    Ok(Some(file))
}

fn parse_committed_lines(
    committed: &[u8],
    max_seq: &mut u64,
    mut entries: Option<&mut Vec<JournalEntry>>,
) -> Result<(), CasError> {
    for raw_line in committed.split(|&b| b == b'\n') {
        if raw_line.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(raw_line)
            .map_err(|_| CasError::BadFormat("non-utf8 committed line in refs.journal"))?;
        let entry: JournalEntry = serde_json::from_str(text)
            .map_err(|_| CasError::BadFormat("malformed committed JSON line in refs.journal"))?;
        validate_entry(&entry)?;
        *max_seq = (*max_seq).max(entry.seq);
        if let Some(out) = entries.as_deref_mut() {
            out.push(entry);
        }
    }
    Ok(())
}

impl RefJournal {
    /// Read all newline-committed entries under a shared `flock`, tolerating an
    /// incomplete/torn trailing line without losing earlier committed entries.
    pub fn read_all(&self) -> Result<Vec<JournalEntry>, CasError> {
        let Some(mut file) = open_journal_for_read(&self.path)? else {
            return Ok(Vec::new());
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let Some(last_newline) = bytes.iter().rposition(|&b| b == b'\n') else {
            return Ok(Vec::new());
        };

        let mut entries = Vec::new();
        let mut max_seq = 0_u64;
        parse_committed_lines(&bytes[..last_newline], &mut max_seq, Some(&mut entries))?;
        Ok(entries)
    }

    /// Return the highest committed `seq` in `refs.journal`, or `0` if missing/empty.
    pub fn latest_seq(&self) -> Result<u64, CasError> {
        let Some(mut file) = open_journal_for_read(&self.path)? else {
            return Ok(0);
        };
        let meta = file.metadata()?;
        let file_len = meta.len();
        let dev = meta.dev();
        let ino = meta.ino();

        let cached = latest_seq_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.path)
            .copied()
            .filter(|entry| entry.dev == dev && entry.ino == ino && file_len >= entry.valid_end);

        if let Some(entry) = cached {
            if file_len == entry.valid_end {
                return Ok(entry.max_seq);
            }
            if entry.valid_end > 0 {
                file.seek(SeekFrom::Start(entry.valid_end - 1))?;
                let cap = usize::try_from(file_len - (entry.valid_end - 1)).unwrap_or(0);
                let mut tail = Vec::with_capacity(cap);
                file.read_to_end(&mut tail)?;
                if tail.first() == Some(&b'\n') {
                    let delta = &tail[1..];
                    let Some(last_newline) = delta.iter().rposition(|&b| b == b'\n') else {
                        return Ok(entry.max_seq);
                    };
                    let mut max_seq = entry.max_seq;
                    parse_committed_lines(&delta[..last_newline], &mut max_seq, None)?;
                    let rel_u64 = u64::try_from(last_newline).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "journal offset overflow")
                    })?;
                    store_latest_seq_cache(
                        &self.path,
                        ValidatedPrefix {
                            dev,
                            ino,
                            valid_end: entry.valid_end + rel_u64 + 1,
                            max_seq,
                        },
                    );
                    return Ok(max_seq);
                }
            }
        }

        // First read or unvalidated/replaced prefix: validate from byte 0 so any
        // corrupt committed line fails closed before entering the prefix cache.
        file.seek(SeekFrom::Start(0))?;
        let cap = usize::try_from(file_len).unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        file.read_to_end(&mut bytes)?;
        let Some(last_newline) = bytes.iter().rposition(|&b| b == b'\n') else {
            store_latest_seq_cache(
                &self.path,
                ValidatedPrefix {
                    dev,
                    ino,
                    valid_end: 0,
                    max_seq: 0,
                },
            );
            return Ok(0);
        };

        let mut max_seq = 0_u64;
        parse_committed_lines(&bytes[..last_newline], &mut max_seq, None)?;
        let end_u64 = u64::try_from(last_newline)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "journal offset overflow"))?;
        store_latest_seq_cache(
            &self.path,
            ValidatedPrefix {
                dev,
                ino,
                valid_end: end_u64 + 1,
                max_seq,
            },
        );
        Ok(max_seq)
    }

    /// Return entries strictly newer than `pg_latest_seq` (`seq > pg_latest_seq`)
    /// after validating monotonic `seq` ordering and per-ref fast-forward
    /// chaining inside the replay window.
    pub fn reconcile_entries_after(
        &self,
        pg_latest_seq: u64,
    ) -> Result<Vec<JournalEntry>, CasError> {
        let entries = self.read_all()?;
        let mut prev_seq = 0_u64;
        for entry in &entries {
            if entry.seq <= prev_seq {
                return Err(CasError::BadFormat("non-monotonic seq in refs.journal"));
            }
            prev_seq = entry.seq;
        }

        let suffix: Vec<JournalEntry> = entries
            .into_iter()
            .filter(|entry| entry.seq > pg_latest_seq)
            .collect();

        let mut latest_per_ref: BTreeMap<(&str, &str), &Digest> = BTreeMap::new();
        for entry in &suffix {
            let key = (entry.project.as_str(), entry.name.as_str());
            if let Some(previous_new) = latest_per_ref.get(&key)
                && entry.old_snapshot.as_ref() != Some(*previous_new)
            {
                return Err(CasError::BadFormat(
                    "broken fast-forward ref chain in refs.journal",
                ));
            }
            latest_per_ref.insert(key, &entry.new_snapshot);
        }
        Ok(suffix)
    }
}

impl Store {
    /// Path to `<cas_root>/refs.journal`.
    pub fn refs_journal_path(&self) -> PathBuf {
        self.root().join(REFS_JOURNAL)
    }

    /// Return a [`RefJournal`] handle bound to `<cas_root>/refs.journal`.
    pub fn ref_journal(&self) -> RefJournal {
        RefJournal::new(self.refs_journal_path())
    }

    /// Append and `fsync` a committed entry to `<cas_root>/refs.journal`.
    pub fn append_ref_journal(&self, entry: &JournalEntry) -> Result<(), CasError> {
        self.ref_journal().append(entry)
    }

    /// Read all committed lines from `<cas_root>/refs.journal` (crash-safe
    /// against an incomplete trailing line).
    pub fn read_ref_journal(&self) -> Result<Vec<JournalEntry>, CasError> {
        self.ref_journal().read_all()
    }

    /// Return the latest committed `seq` in `<cas_root>/refs.journal` (`0` if empty).
    pub fn latest_seq(&self) -> Result<u64, CasError> {
        self.ref_journal().latest_seq()
    }

    /// Return strictly fast-forward journal entries with `seq > pg_latest_seq`.
    pub fn reconcile_entries_after(
        &self,
        pg_latest_seq: u64,
    ) -> Result<Vec<JournalEntry>, CasError> {
        self.ref_journal().reconcile_entries_after(pg_latest_seq)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "spawn-cas-journal-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_entry(seq: u64, old_seq: Option<u64>) -> JournalEntry {
        JournalEntry {
            seq,
            project: "spawn".to_string(),
            name: "main".to_string(),
            kind: "main".to_string(),
            old_snapshot: old_seq.map(|n| Digest::parse(&format!("sha256:{n:064x}")).expect("old")),
            new_snapshot: Digest::parse(&format!("sha256:{seq:064x}")).expect("new"),
            git_oid: GitOid::parse_hex(&format!("{seq:040x}")).expect("oid"),
            at_ms: i64::try_from(seq * 1000).expect("ms"),
        }
    }

    #[test]
    fn latest_seq_missing_and_empty_returns_zero() {
        let scratch = ScratchDir::new("missing-empty");
        let journal = RefJournal::new(scratch.path().join("refs.journal"));
        assert_eq!(journal.latest_seq().expect("missing"), 0);

        fs::write(journal.path(), b"").expect("create empty");
        assert_eq!(journal.latest_seq().expect("empty"), 0);
    }

    #[test]
    fn latest_seq_tracks_200_sequential_appends_incrementally() {
        let scratch = ScratchDir::new("seq-200");
        let journal = RefJournal::new(scratch.path().join("refs.journal"));
        let mut prev = None;
        for seq in 1..=200 {
            let entry = sample_entry(seq, prev);
            journal.append(&entry).expect("append");
            assert_eq!(journal.latest_seq().expect("latest_seq hit 1"), seq);
            assert_eq!(journal.latest_seq().expect("latest_seq hit 2"), seq);
            prev = Some(seq);
        }
        assert_eq!(journal.read_all().expect("read_all").len(), 200);
    }

    #[test]
    fn latest_seq_ignores_torn_tail_and_recovers_after_heal() {
        let scratch = ScratchDir::new("torn-tail");
        let journal = RefJournal::new(scratch.path().join("refs.journal"));
        journal.append(&sample_entry(1, None)).expect("append 1");
        assert_eq!(journal.latest_seq().expect("seq 1"), 1);

        let mut raw = fs::OpenOptions::new()
            .append(true)
            .open(journal.path())
            .expect("open append");
        raw.write_all(b"{\"seq\":99,\"partial\":true")
            .expect("write torn tail");
        drop(raw);

        assert_eq!(journal.latest_seq().expect("ignore torn tail"), 1);

        journal
            .append(&sample_entry(2, Some(1)))
            .expect("append 2 heals");
        assert_eq!(journal.latest_seq().expect("seq 2 after heal"), 2);
        assert_eq!(journal.read_all().expect("read_all").len(), 2);
    }

    #[test]
    fn latest_seq_fails_closed_on_corrupt_middle_line() {
        let scratch = ScratchDir::new("corrupt-mid");
        let journal = RefJournal::new(scratch.path().join("refs.journal"));
        journal.append(&sample_entry(1, None)).expect("append 1");
        let mut raw = fs::OpenOptions::new()
            .append(true)
            .open(journal.path())
            .expect("open append");
        raw.write_all(b"{\"seq\":2,\"corrupt\":\n")
            .expect("write corrupt committed line");
        drop(raw);
        journal.append(&sample_entry(2, Some(1))).expect("append 2");

        let err = journal.latest_seq().expect_err("must fail closed");
        assert!(matches!(
            err,
            CasError::BadFormat("malformed committed JSON line in refs.journal")
        ));
    }

    #[test]
    fn latest_seq_invalidates_cache_on_truncation_or_replacement() {
        let scratch = ScratchDir::new("truncate-replace");
        let journal = RefJournal::new(scratch.path().join("refs.journal"));
        for seq in 1..=5 {
            journal
                .append(&sample_entry(seq, (seq > 1).then_some(seq - 1)))
                .expect("append");
        }
        assert_eq!(journal.latest_seq().expect("seq 5"), 5);

        // Truncate shorter cleanly to first entry: cache must reset and return 1.
        let line1 = format!(
            "{}\n",
            serde_json::to_string(&sample_entry(1, None)).expect("serialize 1")
        );
        fs::write(journal.path(), line1.as_bytes()).expect("truncate rewrite");
        assert_eq!(journal.latest_seq().expect("seq 1 after truncate"), 1);

        // Atomic replacement with new inode (seq 10) must miss stale inode entry.
        let replacement = scratch.path().join("refs.journal.next");
        let line10 = format!(
            "{}\n",
            serde_json::to_string(&sample_entry(10, None)).expect("serialize 10")
        );
        fs::write(&replacement, line10.as_bytes()).expect("write replacement");
        fs::rename(&replacement, journal.path()).expect("atomic replace");
        assert_eq!(journal.latest_seq().expect("seq 10 after replace"), 10);
    }
}
