//! Append-only durability journal (`<cas_root>/refs.journal`) for D6 ref transitions.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::store::{open_plain_file, open_plain_with, sync_parent_dir};
use crate::{CasError, Digest, GitOid, Store};

pub(crate) const REFS_JOURNAL: &str = "refs.journal";
const TAIL_SCAN_CHUNK: usize = 8192;
const JOURNAL_READ_CHUNK: usize = 8192;
const MAX_JOURNAL_LINE_BYTES: usize = 1 << 20;
const LATEST_SEQ_CACHE_MAX_ENTRIES: usize = 512;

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
    /// Previous snapshot (`None` when newly created).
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

fn offset_u64(v: usize) -> io::Result<u64> {
    u64::try_from(v)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "journal offset overflow"))
}

fn find_last_committed_end(file: &mut fs::File, file_len: u64) -> io::Result<u64> {
    let (mut buf, mut cursor) = ([0_u8; TAIL_SCAN_CHUNK], file_len);
    while cursor > 0 {
        let step_u64 = cursor.min(TAIL_SCAN_CHUNK as u64);
        let step = usize::try_from(step_u64).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "journal chunk size overflow")
        })?;
        let start = cursor - step_u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..step])?;
        if let Some(rel) = buf[..step].iter().rposition(|&b| b == b'\n') {
            return Ok(start + offset_u64(rel)? + 1);
        }
        cursor = start;
    }
    Ok(0)
}

fn heal_torn_tail_and_seek(file: &mut fs::File, file_len: u64) -> io::Result<()> {
    if file_len == 0 {
        file.seek(SeekFrom::Start(0))?;
        return Ok(());
    }
    let mut last = [0_u8; 1];
    file.seek(SeekFrom::Start(file_len - 1))?;
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        file.seek(SeekFrom::Start(file_len))?;
    } else {
        let valid_end = find_last_committed_end(file, file_len)?;
        file.set_len(valid_end)?;
        file.sync_all()?;
        file.seek(SeekFrom::Start(valid_end))?;
    }
    Ok(())
}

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
    let file = match open_plain_file(path) {
        Ok(file) => file,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    file.lock_shared()?;
    Ok(Some(file))
}

fn parse_committed_line(
    raw_line: &[u8],
    max_seq: &mut u64,
    entries: Option<&mut Vec<JournalEntry>>,
) -> Result<(), CasError> {
    if raw_line.is_empty() {
        return Ok(());
    }
    let text = std::str::from_utf8(raw_line)
        .map_err(|_| CasError::BadFormat("non-utf8 committed line in refs.journal"))?;
    let entry: JournalEntry = serde_json::from_str(text)
        .map_err(|_| CasError::BadFormat("malformed committed JSON line in refs.journal"))?;
    validate_entry(&entry)?;
    *max_seq = (*max_seq).max(entry.seq);
    if let Some(out) = entries {
        out.push(entry);
    }
    Ok(())
}

fn parse_journal_stream(
    reader: &mut impl Read,
    start_offset: u64,
    mut max_seq: u64,
    mut entries: Option<&mut Vec<JournalEntry>>,
) -> Result<(u64, u64), CasError> {
    let mut chunk = [0_u8; JOURNAL_READ_CHUNK];
    let mut line = Vec::new();
    let mut position = start_offset;
    let mut valid_end = start_offset;
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return Ok((valid_end, max_seq)),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        let mut at = 0;
        while at < n {
            let rest = &chunk[at..n];
            if let Some(rel) = rest.iter().position(|&b| b == b'\n') {
                let piece = &rest[..rel];
                if line.len().saturating_add(piece.len()) > MAX_JOURNAL_LINE_BYTES {
                    return Err(CasError::BadFormat(
                        "refs.journal line exceeds the 1 MiB cap",
                    ));
                }
                line.extend_from_slice(piece);
                parse_committed_line(&line, &mut max_seq, entries.as_deref_mut())?;
                line.clear();
                let newline_end = at + rel + 1;
                valid_end = position
                    .checked_add(offset_u64(newline_end)?)
                    .ok_or(CasError::BadFormat("journal offset overflow"))?;
                at = newline_end;
            } else {
                if line.len().saturating_add(rest.len()) > MAX_JOURNAL_LINE_BYTES {
                    return Err(CasError::BadFormat(
                        "refs.journal line exceeds the 1 MiB cap",
                    ));
                }
                line.extend_from_slice(rest);
                at = n;
            }
        }
        position = position
            .checked_add(offset_u64(n)?)
            .ok_or(CasError::BadFormat("journal offset overflow"))?;
    }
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

    /// Acquire exclusive `flock`, heal any torn trailing fragment, append one entry, and `fsync`.
    pub fn append(&self, entry: &JournalEntry) -> Result<(), CasError> {
        validate_entry(entry)?;
        let mut line = serde_json::to_string(entry)
            .map_err(|_| CasError::BadFormat("failed to serialize journal entry"))?;
        line.push('\n');

        let existed = match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_file() => true,
            Ok(_) => return Err(CasError::NotPlain(self.path.clone())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };

        let mut opts = fs::OpenOptions::new();
        opts.create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        let mut file = open_plain_with(&self.path, &opts)?;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.lock()?;
        let file_len = file.metadata()?.len();
        heal_torn_tail_and_seek(&mut file, file_len)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        if !existed {
            sync_parent_dir(&self.path)?;
        }
        Ok(())
    }

    /// Read all newline-committed entries under a shared `flock`.
    pub fn read_all(&self) -> Result<Vec<JournalEntry>, CasError> {
        let Some(mut file) = open_journal_for_read(&self.path)? else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        parse_journal_stream(&mut file, 0, 0, Some(&mut entries))?;
        Ok(entries)
    }

    /// Return the highest committed `seq` in `refs.journal`, or `0` if missing/empty.
    pub fn latest_seq(&self) -> Result<u64, CasError> {
        let Some(mut file) = open_journal_for_read(&self.path)? else {
            return Ok(0);
        };
        let meta = file.metadata()?;
        let (file_len, dev, ino) = (meta.len(), meta.dev(), meta.ino());
        let cached = latest_seq_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.path)
            .copied()
            .filter(|e| e.dev == dev && e.ino == ino && file_len >= e.valid_end);

        if let Some(entry) = cached {
            if file_len == entry.valid_end {
                return Ok(entry.max_seq);
            }
            if entry.valid_end > 0 {
                file.seek(SeekFrom::Start(entry.valid_end))?;
                let (valid_end, seq) =
                    parse_journal_stream(&mut file, entry.valid_end, entry.max_seq, None)?;
                store_latest_seq_cache(
                    &self.path,
                    ValidatedPrefix {
                        dev,
                        ino,
                        valid_end,
                        max_seq: seq,
                    },
                );
                return Ok(seq);
            }
        }
        file.seek(SeekFrom::Start(0))?;
        let (valid_end, max_seq) = parse_journal_stream(&mut file, 0, 0, None)?;
        store_latest_seq_cache(
            &self.path,
            ValidatedPrefix {
                dev,
                ino,
                valid_end,
                max_seq,
            },
        );
        Ok(max_seq)
    }

    /// Return strictly fast-forward entries with `seq > pg_latest_seq`.
    pub fn reconcile_entries_after(
        &self,
        pg_latest_seq: u64,
    ) -> Result<Vec<JournalEntry>, CasError> {
        let entries = self.read_all()?;
        if entries.windows(2).any(|w| w[1].seq <= w[0].seq) {
            return Err(CasError::BadFormat("non-monotonic seq in refs.journal"));
        }
        let suffix: Vec<JournalEntry> = entries
            .into_iter()
            .filter(|e| e.seq > pg_latest_seq)
            .collect();
        let mut latest_per_ref: BTreeMap<(&str, &str), &Digest> = BTreeMap::new();
        for entry in &suffix {
            let key = (entry.project.as_str(), entry.name.as_str());
            if let Some(prev_new) = latest_per_ref.insert(key, &entry.new_snapshot)
                && entry.old_snapshot.as_ref() != Some(prev_new)
            {
                return Err(CasError::BadFormat(
                    "broken fast-forward ref chain in refs.journal",
                ));
            }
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

    /// Read all committed lines from `<cas_root>/refs.journal`.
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
