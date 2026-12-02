//! A root's `.sources` and the mirrors in it, reached through descriptors
//! opened once ([`open_canonical_root_dir`], [`open_sources_dir_at`]) and
//! never through a path looked up again: a `.sources` replaced after it
//! was opened (by a link, or by another directory) is not where a clone is
//! published, a removal runs or a layout is read. Nothing here follows a
//! link: every open below a pinned directory is `O_NOFOLLOW`, every stat
//! `AT_SYMLINK_NOFOLLOW`.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use rustix::path::Arg;

/// A root's directory of mirrors.
pub(super) const SOURCES: &str = ".sources";

/// How a directory below a pinned one is opened: only a directory, never
/// through a link.
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// `root` as its links resolve ([`spawn_host::canonical_root`]), made
/// first when `create`, and a descriptor of that directory.
pub(super) fn open_canonical_root_dir(
    root: &Path,
    create: bool,
) -> std::io::Result<(PathBuf, OwnedFd)> {
    if create {
        std::fs::create_dir_all(root)?;
    }
    let canonical = spawn_host::canonical_root(root);
    let directory = rustix::fs::openat(
        CWD,
        canonical.as_path(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok((canonical, directory))
}

/// The `.sources` of the root `root_fd`, made first when `create`
/// (`mkdirat` makes no link's target), opened as the directory it is now:
/// a link there (`ELOOP`) or a file (`ENOTDIR`) is an error, nothing there
/// is [`std::io::ErrorKind::NotFound`], and the descriptor stays that
/// directory whatever is put at the name later.
pub(super) fn open_sources_dir_at(root_fd: &OwnedFd, create: bool) -> std::io::Result<OwnedFd> {
    if create {
        match rustix::fs::mkdirat(root_fd, SOURCES, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(rustix::fs::openat(
        root_fd,
        SOURCES,
        DIR_FLAGS,
        Mode::empty(),
    )?)
}

/// Whether the `.sources` of the root `root_fd` is still the directory
/// `sources` (its device and inode), not something put at the name since
/// it was opened.
pub(super) fn is_sources_of(root_fd: &OwnedFd, sources: &OwnedFd) -> bool {
    match (
        rustix::fs::statat(root_fd, SOURCES, AtFlags::SYMLINK_NOFOLLOW),
        rustix::fs::fstat(sources),
    ) {
        (Ok(named), Ok(held)) => (named.st_dev, named.st_ino) == (held.st_dev, held.st_ino),
        _ => false,
    }
}

/// Remove `name` in the directory `parent`, and everything under it,
/// through descriptors alone: a directory is opened through `parent`
/// (never through a link), emptied from its own descriptor and removed; a
/// file or a link is unlinked (a link's target is never touched). Nothing
/// there is fine.
pub(super) fn remove_entry_at<P: Arg + Copy>(parent: &OwnedFd, name: P) -> std::io::Result<()> {
    let stat = match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
        let directory = rustix::fs::openat(parent, name, DIR_FLAGS, Mode::empty())?;
        for child in entry_names(&directory)? {
            remove_entry_at(&directory, child.as_c_str())?;
        }
        drop(directory);
        rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    } else {
        rustix::fs::unlinkat(parent, name, AtFlags::empty())?;
    }
    Ok(())
}

/// The names in the directory `directory`, but `.` and `..`.
fn entry_names(directory: &OwnedFd) -> std::io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// Whether `name` in the directory `parent` is laid out as a bare
/// repository of its own, read through descriptors alone: a directory
/// (not a link) holding a `HEAD` file and `objects` and `refs`
/// directories, no `objects/info/alternates` (objects borrowed from
/// elsewhere), and no link anywhere in it ([`holds_no_link_at`]).
pub(super) fn mirror_layout_safe_at<P: Arg>(parent: &OwnedFd, name: P) -> bool {
    let Ok(mirror) = rustix::fs::openat(parent, name, DIR_FLAGS, Mode::empty()) else {
        return false;
    };
    let is = |entry: &str, kind: FileType| {
        rustix::fs::statat(&mirror, entry, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == kind)
    };
    is("HEAD", FileType::RegularFile)
        && is("objects", FileType::Directory)
        && is("refs", FileType::Directory)
        && matches!(
            rustix::fs::statat(
                &mirror,
                "objects/info/alternates",
                AtFlags::SYMLINK_NOFOLLOW
            ),
            Err(Errno::NOENT)
        )
        && holds_no_link_at(&mirror)
}

/// Whether nothing under the directory `directory`, read through
/// descriptors and never through a link, is one; an entry that cannot be
/// read counts as one.
fn holds_no_link_at(directory: &OwnedFd) -> bool {
    let Ok(names) = entry_names(directory) else {
        return false;
    };
    names.iter().all(|name| {
        rustix::fs::statat(directory, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
            |stat| match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => false,
                FileType::Directory => {
                    rustix::fs::openat(directory, name.as_c_str(), DIR_FLAGS, Mode::empty())
                        .is_ok_and(|child| holds_no_link_at(&child))
                }
                _ => true,
            },
        )
    })
}
