//! Removing a judged candidate, the very entry judged: its parent opened
//! by its canonical path and checked by identity, the entry opened through
//! that descriptor without following a symlink and checked the same way, a
//! directory emptied from its own descriptor (every entry stated first:
//! staying on its filesystem and the user's own entries, stopping at a
//! transcript or a D6 store), and last its name unlinked while that name
//! still holds it. Below the parent no path is resolved again, no symlink
//! is followed and nothing is renamed.

use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;

use super::super::paths::{DIR_FLAGS, same_entry};
use super::verdict::Candidate;
use super::walk::{D6_STATE_DIR, is_transcript};

/// Any entry but a directory, opened without following a symlink or
/// blocking (a FIFO does not block).
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

/// The owner's read, write and search bits: an emptied directory needs
/// them (a gate's checkout holds read-only git object directories).
const OWNER_RWX: u32 = 0o700;

/// Why a removal did not finish.
#[derive(Debug)]
pub(super) enum Removal {
    /// The entry, or its parent, is not the one judged: nothing removed.
    Moved,
    /// Stopped part way, and why: what was removed stays removed.
    Failed(String),
}

/// Removes `candidate`, as judged, as the user `uid`.
pub(super) fn remove(candidate: &Candidate, uid: u32) -> Result<(), Removal> {
    let name = candidate.path.file_name().ok_or(Removal::Moved)?;
    let parent = File::open(&candidate.parent).map_err(|_| Removal::Moved)?;
    if !is(&parent, candidate.parent_id) {
        return Err(Removal::Moved);
    }
    let judged = (candidate.meta.dev(), candidate.meta.ino());
    let failed = |error: Errno| Removal::Failed(format!("{}: {error}", candidate.path.display()));
    if !candidate.meta.is_dir() {
        let file = open_at(&parent, name, FILE_FLAGS).map_err(|_| Removal::Moved)?;
        if !is(&file, judged) {
            return Err(Removal::Moved);
        }
        return rustix::fs::unlinkat(&parent, name, AtFlags::empty()).map_err(failed);
    }
    let dir = open_at(&parent, name, DIR_FLAGS).map_err(|_| Removal::Moved)?;
    if !is(&dir, judged) {
        return Err(Removal::Moved);
    }
    let root = rustix::fs::fstat(&dir).map_err(failed)?;
    empty(&dir, &root, uid, &candidate.path).map_err(Removal::Failed)?;
    drop(dir);
    if !open_at(&parent, name, DIR_FLAGS).is_ok_and(|again| is(&again, judged)) {
        return Err(Removal::Failed(format!(
            "{}: emptied, but its name no longer holds it: what is there now is left",
            candidate.path.display()
        )));
    }
    rustix::fs::unlinkat(&parent, name, AtFlags::REMOVEDIR).map_err(failed)
}

fn open_at(dir: &File, name: &OsStr, flags: OFlags) -> rustix::io::Result<File> {
    rustix::fs::openat(dir, name, flags, Mode::empty()).map(File::from)
}

/// Whether the open `file` is the entry with this device and inode.
fn is(file: &File, id: (u64, u64)) -> bool {
    file.metadata()
        .is_ok_and(|meta| (meta.dev(), meta.ino()) == id)
}

/// Empties the directory `dir` (shown as `shown`) from its own descriptor,
/// each entry stated through it first (no symlink followed): a
/// subdirectory opened through it, checked to be the entry stated, emptied
/// and removed; anything else (a file, a symlink, a socket) unlinked. An
/// entry on another filesystem than `root`'s, another user's than `uid`'s,
/// a transcript or a D6 store stops it, as does one that cannot be stated.
fn empty(dir: &File, root: &Stat, uid: u32, shown: &Path) -> Result<(), String> {
    let failed = |error: Errno| format!("{}: {error}", shown.display());
    writable(dir).map_err(|error| format!("{}: {error}", shown.display()))?;
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name().to_owned();
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    for name in names {
        let path = shown.join(OsStr::from_bytes(name.as_bytes()));
        let failed = |error: Errno| format!("{}: {error}", path.display());
        if is_transcript(&path) {
            return Err(format!("{} is a transcript: never removed", path.display()));
        }
        let stat = match rustix::fs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(failed(error)),
        };
        if stat.st_dev != root.st_dev {
            return Err(format!("{} is on another filesystem", path.display()));
        }
        if stat.st_uid != uid {
            return Err(format!("{} is another user's", path.display()));
        }
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::empty()).map_err(failed)?;
            continue;
        }
        if name.as_bytes() == D6_STATE_DIR.as_bytes() {
            return Err(format!("{} is a D6 store's: never removed", path.display()));
        }
        let child = open_at(dir, OsStr::from_bytes(name.as_bytes()), DIR_FLAGS).map_err(failed)?;
        if !same_entry(&child, &stat) {
            return Err(format!("{} changed while it was removed", path.display()));
        }
        empty(&child, root, uid, &path)?;
        drop(child);
        rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR).map_err(failed)?;
    }
    Ok(())
}

/// Gives the owner [`OWNER_RWX`] on `dir` where it lacks any of them.
fn writable(dir: &File) -> std::io::Result<()> {
    let mode = dir.metadata()?.permissions().mode();
    if mode & OWNER_RWX == OWNER_RWX {
        return Ok(());
    }
    dir.set_permissions(Permissions::from_mode(mode | OWNER_RWX))
}
