//! One walk of a candidate, from descriptors ([`walk_fd`]): no symlink
//! followed, no other filesystem entered, nothing that cannot be read
//! passed over. It finds the candidate's size, its newest change, the files
//! whose names say they can prove a process alive ([`Mark`]), the identities
//! `/proc/locks` can name, and the first thing in it that refuses it
//! whatever its age (another filesystem, another user's entry, a D6 store,
//! a transcript, something unreadable).

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rustix::fs::{FileType, Mode, OFlags};

use super::super::paths::{Entry, walk_fd};
use super::verdict::SkipReason;

/// The most of a pid file, owner record or socket lock read.
const HEAD_BYTES: u64 = 4096;

/// The directory a D6 store keeps its own state in (`<root>/.d6`): a tree
/// holding one is a store's, never scratch.
pub(super) const D6_STATE_DIR: &str = ".d6";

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
pub(in crate::gc) struct Footprint {
    /// The apparent bytes of its regular files (its own, for a file).
    pub(super) bytes: u64,
    /// The newest mtime of anything in it, itself included.
    pub(super) newest: SystemTime,
    /// Its marks, in the order walked.
    pub(super) marks: Vec<Mark>,
    /// The device and inode of it and of everything in it, where
    /// `/proc/locks` can name a lock on one (Linux; empty elsewhere).
    pub(super) ids: Vec<(u64, u64)>,
    /// The first thing found in it that keeps it whatever else holds:
    /// another filesystem (never entered) or a D6 store
    /// (OutsideAllowedRoot), another user's entry (NotOwned, never
    /// entered), a transcript (HoldsTranscript), a directory that cannot
    /// be read or an entry that cannot be stated (Unreadable).
    pub(in crate::gc) refused: Option<SkipReason>,
}

impl Footprint {
    fn refuse(&mut self, reason: SkipReason) {
        self.refused.get_or_insert(reason);
    }

    /// Takes in one entry, owned or not by `uid`: whether to enter it.
    fn visit(&mut self, entry: &Entry<'_>, uid: u32) -> bool {
        self.newest = self.newest.max(entry.modified());
        #[cfg(target_os = "linux")]
        self.ids.push((entry.stat.st_dev, entry.stat.st_ino));
        if !entry.same_fs {
            self.refuse(SkipReason::OutsideAllowedRoot);
            return false;
        }
        if entry.stat.st_uid != uid {
            self.refuse(SkipReason::NotOwned);
            return false;
        }
        match entry.kind() {
            FileType::Directory => {
                if entry.path.file_name() == Some(OsStr::new(D6_STATE_DIR)) {
                    self.refuse(SkipReason::OutsideAllowedRoot);
                }
                true
            }
            FileType::RegularFile => {
                self.bytes = self.bytes.saturating_add(entry.size());
                if is_transcript(entry.path) {
                    self.refuse(SkipReason::HoldsTranscript);
                }
                self.marks.extend(Mark::of(entry.path));
                false
            }
            _ => false,
        }
    }
}

/// Walks `path`, whose own metadata is `meta`, as the user `uid`: every
/// entry in it must be `uid`'s.
pub(in crate::gc) fn footprint(path: &Path, meta: &fs::Metadata, uid: u32) -> Footprint {
    let mut found = Footprint {
        bytes: 0,
        newest: modified(meta),
        marks: Vec::new(),
        ids: Vec::new(),
        refused: None,
    };
    #[cfg(target_os = "linux")]
    found.ids.push((meta.dev(), meta.ino()));
    if !meta.is_dir() {
        found.bytes = meta.len();
        return found;
    }
    let walked = walk_fd(path, meta, &mut |entry| found.visit(entry, uid));
    if walked.is_err() {
        found.refuse(SkipReason::Unreadable);
    }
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
