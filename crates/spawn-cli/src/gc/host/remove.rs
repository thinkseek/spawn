//! Removing a judged candidate, the very entry judged: its parent opened
//! by its canonical path and checked by identity, the entry opened through
//! that descriptor without following a symlink and checked the same way, a
//! directory emptied from its own descriptor (staying on its filesystem,
//! stopping at a transcript), and last its name unlinked while that name
//! still holds it. Below the parent no path is resolved again, no symlink
//! is followed and nothing is renamed.

use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{AtFlags, Dir, Mode, OFlags};
use rustix::io::Errno;

use super::verdict::Candidate;
use super::walk::is_transcript;

/// A directory, opened without following a symlink or blocking.
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

/// Any other entry, opened the same way (a FIFO does not block).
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

/// Removes `candidate`, as judged.
pub(super) fn remove(candidate: &Candidate) -> Result<(), Removal> {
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
    empty(&dir, judged.0, &candidate.path).map_err(Removal::Failed)?;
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

/// Empties the directory `dir` (shown as `shown`) from its own descriptor:
/// a subdirectory opened through it, checked to be on `dev`, emptied and
/// removed; anything else (a file, a symlink, a socket) unlinked. A
/// transcript or another filesystem stops it.
fn empty(dir: &File, dev: u64, shown: &Path) -> Result<(), String> {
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
        let name = OsStr::from_bytes(name.as_bytes());
        let path = shown.join(name);
        let failed = |error: Errno| format!("{}: {error}", path.display());
        if is_transcript(Path::new(name)) {
            return Err(format!("{} is a transcript: never removed", path.display()));
        }
        match open_at(dir, name, DIR_FLAGS) {
            Ok(child) => {
                if !child.metadata().is_ok_and(|meta| meta.dev() == dev) {
                    return Err(format!("{} is on another filesystem", path.display()));
                }
                empty(&child, dev, &path)?;
                drop(child);
                rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(failed)?;
            }
            Err(Errno::NOENT) => {}
            // Not a directory (or one that will not open, which unlinking
            // as a file then refuses): unlinked, never followed.
            Err(_) => rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(failed)?,
        }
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
