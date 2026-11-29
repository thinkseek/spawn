//! One walk of a candidate, no symlink followed and no other filesystem
//! entered: its size, its newest change, the files whose names say they can
//! prove a process alive ([`Mark`]), and the first thing in it that refuses
//! it whatever its age (another filesystem, a D6 store, a transcript).

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rustix::fs::{Mode, OFlags};

use super::super::paths::walk_no_follow;
use super::verdict::SkipReason;

/// The most of a pid file, owner record or socket lock read.
const HEAD_BYTES: u64 = 4096;

/// The directory a D6 store keeps its own state in (`<root>/.d6`): a tree
/// holding one is a store's, never scratch.
const D6_STATE_DIR: &str = ".d6";

/// A transcript's extension: transcripts are never removed.
const TRANSCRIPT_EXTENSION: &str = "jsonl";

/// A file that can prove a process alive, by its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Mark {
    /// Cargo's build lock (`<target>/<profile>/.cargo-lock`), flock-held
    /// while cargo builds there.
    CargoLock(PathBuf),
    /// A postmaster's `postmaster.pid`, or its socket lock
    /// `.s.PGSQL.<port>.lock`: the postmaster's pid on the first line.
    Postmaster(PathBuf),
    /// A gate scratch's owner record (`.gate-owner`, scripts/disk.sh).
    Owner(PathBuf),
    /// Any other `*.pid`: a pid on the first line.
    PidFile(PathBuf),
    /// Any other `*.lock`, flock-held while its process runs.
    Lock(PathBuf),
}

impl Mark {
    /// The mark the regular file at `path` is, by its name (its extension
    /// in any case), if any.
    fn of(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let extension = path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase);
        let mark: fn(PathBuf) -> Self = match (name, extension.as_deref()) {
            (".cargo-lock", _) => Self::CargoLock,
            ("postmaster.pid", _) => Self::Postmaster,
            (".gate-owner", _) => Self::Owner,
            (_, Some("lock")) if name.starts_with(".s.PGSQL.") => Self::Postmaster,
            (_, Some("pid")) => Self::PidFile,
            (_, Some("lock")) => Self::Lock,
            _ => return None,
        };
        Some(mark(path.to_path_buf()))
    }
}

/// What one walk of a candidate found.
#[derive(Debug)]
pub(super) struct Footprint {
    /// The apparent bytes of its regular files (its own, for a file).
    pub(super) bytes: u64,
    /// The newest mtime of anything in it, itself included.
    pub(super) newest: SystemTime,
    /// Its marks, in the order walked.
    pub(super) marks: Vec<Mark>,
    /// The first thing found in it that keeps it whatever else holds:
    /// another filesystem (never entered) or a D6 store
    /// (OutsideAllowedRoot), a transcript (HoldsTranscript).
    pub(super) refused: Option<SkipReason>,
}

/// Walks `path`, whose own metadata is `meta`.
pub(super) fn footprint(path: &Path, meta: &fs::Metadata) -> Footprint {
    let mut found = Footprint {
        bytes: 0,
        newest: modified(meta),
        marks: Vec::new(),
        refused: None,
    };
    if !meta.is_dir() {
        found.bytes = meta.len();
        return found;
    }
    let device = meta.dev();
    walk_no_follow(path, &mut |entry, entry_meta| {
        found.newest = found.newest.max(modified(entry_meta));
        if entry_meta.dev() != device {
            found.refused.get_or_insert(SkipReason::OutsideAllowedRoot);
            return false;
        }
        if entry_meta.is_dir() && entry.file_name() == Some(OsStr::new(D6_STATE_DIR)) {
            found.refused.get_or_insert(SkipReason::OutsideAllowedRoot);
        }
        if entry_meta.is_file() {
            found.bytes = found.bytes.saturating_add(entry_meta.len());
            if is_transcript(entry) {
                found.refused.get_or_insert(SkipReason::HoldsTranscript);
            }
            found.marks.extend(Mark::of(entry));
        }
        true
    });
    found
}

/// Whether `path` names a transcript, by its extension in any case.
pub(super) fn is_transcript(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(TRANSCRIPT_EXTENSION))
}

fn modified(meta: &fs::Metadata) -> SystemTime {
    meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The start of a small file ([`HEAD_BYTES`] at most), opened without
/// following a symlink or blocking on a FIFO.
pub(super) fn read_head(path: &Path) -> std::io::Result<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty())?);
    let mut text = String::new();
    file.take(HEAD_BYTES).read_to_string(&mut text)?;
    Ok(text)
}
