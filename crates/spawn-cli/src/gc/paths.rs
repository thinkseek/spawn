//! Path primitives every host sweep shares: a child named by one plain
//! component, under a parent whose canonical path is checked again; one
//! tree walk from descriptors ([`walk_fd`]), sizes and ages read without
//! following a symlink; removal of a verified entry. A symlink is never
//! followed and never removed through.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;

/// A directory, opened without following a symlink or blocking.
pub(super) const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

fn is_single_normal_name(name: &OsStr) -> Option<String> {
    let mut comps = Path::new(name).components();
    let Some(Component::Normal(norm)) = comps.next() else {
        return None;
    };
    if comps.next().is_some() {
        return None;
    }
    norm.to_str().map(str::to_string)
}

pub(super) fn canonical_real_dir(
    canonical_root: &Path,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<PathBuf>, String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", dir.display())),
    };
    if meta.file_type().is_symlink() {
        warnings.push(format!("refusing symlink directory {}", dir.display()));
        return Ok(None);
    }
    if !meta.is_dir() {
        warnings.push(format!(
            "expected directory, found non-directory {}",
            dir.display()
        ));
        return Ok(None);
    }
    let canon =
        fs::canonicalize(dir).map_err(|err| format!("canonicalize {}: {err}", dir.display()))?;
    if !canon.starts_with(canonical_root) {
        return Err(format!(
            "directory {} resolves outside {}",
            dir.display(),
            canonical_root.display()
        ));
    }
    Ok(Some(canon))
}

pub(super) fn verified_child_path(
    parent_canon: &Path,
    parent_dir: &Path,
    name: &OsStr,
) -> Result<Option<(String, PathBuf, fs::Metadata)>, String> {
    let Some(label) = is_single_normal_name(name) else {
        return Ok(None);
    };
    let child = parent_dir.join(&label);
    let actual_parent = fs::canonicalize(parent_dir)
        .map_err(|err| format!("canonicalize {}: {err}", parent_dir.display()))?;
    if actual_parent != parent_canon {
        return Err(format!(
            "parent directory changed unexpectedly: {}",
            parent_dir.display()
        ));
    }
    let meta = match fs::symlink_metadata(&child) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", child.display())),
    };
    Ok(Some((label, child, meta)))
}

/// One entry a descriptor walk ([`walk_fd`]) reached.
pub(super) struct Entry<'a> {
    /// Its path, shown: never resolved again.
    pub(super) path: &'a Path,
    /// Its own stat, read through its directory's descriptor without
    /// following a symlink.
    pub(super) stat: &'a Stat,
    /// Whether it is on the walked directory's filesystem: one that is not
    /// is never entered.
    pub(super) same_fs: bool,
}

impl Entry<'_> {
    pub(super) fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.stat.st_mode)
    }

    /// Its apparent size.
    pub(super) fn size(&self) -> u64 {
        u64::try_from(self.stat.st_size).unwrap_or(0)
    }

    /// Its mtime: the epoch when it is before it or cannot be told.
    pub(super) fn modified(&self) -> SystemTime {
        let nanos = u32::try_from(self.stat.st_mtime_nsec).unwrap_or(0);
        u64::try_from(self.stat.st_mtime)
            .ok()
            .and_then(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos)))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
}

/// A descriptor walk stopped short: a directory in it would not open or be
/// read, an entry would not be stated, or a directory changed while it was
/// walked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WalkFault;

/// Every entry under the directory `dir`, depth first, from descriptors:
/// `dir` is opened without following a symlink and must still be the
/// directory `meta` describes; each entry is stated through its directory's
/// descriptor (no symlink followed) and `visit` says whether to enter it. A
/// directory is entered only through its parent's descriptor, only on
/// `dir`'s filesystem, and only while it is the entry stated. Fail-closed:
/// whatever cannot be opened, read or stated (but an entry that is gone)
/// stops the walk with a [`WalkFault`], never passed over.
pub(super) fn walk_fd(
    dir: &Path,
    meta: &fs::Metadata,
    visit: &mut dyn FnMut(&Entry<'_>) -> bool,
) -> Result<(), WalkFault> {
    let top = File::from(rustix::fs::open(dir, DIR_FLAGS, Mode::empty()).map_err(|_| WalkFault)?);
    let root = rustix::fs::fstat(&top).map_err(|_| WalkFault)?;
    let found = top
        .metadata()
        .is_ok_and(|now| (now.dev(), now.ino()) == (meta.dev(), meta.ino()));
    if !found {
        return Err(WalkFault);
    }
    walk_at(&top, dir, &root, visit)
}

fn walk_at(
    dir: &File,
    shown: &Path,
    root: &Stat,
    visit: &mut dyn FnMut(&Entry<'_>) -> bool,
) -> Result<(), WalkFault> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(|_| WalkFault)? {
        let name = entry.map_err(|_| WalkFault)?.file_name().to_owned();
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    for name in names {
        let path = shown.join(OsStr::from_bytes(name.as_bytes()));
        let stat = match rustix::fs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(_) => return Err(WalkFault),
        };
        let entry = Entry {
            path: &path,
            stat: &stat,
            same_fs: stat.st_dev == root.st_dev,
        };
        if !(visit(&entry) && entry.same_fs && entry.kind() == FileType::Directory) {
            continue;
        }
        let child = match rustix::fs::openat(dir, name.as_c_str(), DIR_FLAGS, Mode::empty()) {
            Ok(child) => File::from(child),
            Err(Errno::NOENT) => continue,
            Err(_) => return Err(WalkFault),
        };
        if !same_entry(&child, &stat) {
            return Err(WalkFault);
        }
        walk_at(&child, &path, root, visit)?;
    }
    Ok(())
}

/// Whether the open `file` is the entry `stat` describes.
pub(super) fn same_entry(file: &File, stat: &Stat) -> bool {
    rustix::fs::fstat(file).is_ok_and(|now| (now.st_dev, now.st_ino) == (stat.st_dev, stat.st_ino))
}

/// The apparent bytes of the regular files in `path` (its own metadata
/// `meta`), on its filesystem only, read from descriptors ([`walk_fd`]): a
/// size, so what a fault left unwalked is not counted.
pub(super) fn tree_bytes_no_follow(path: &Path, meta: &fs::Metadata) -> u64 {
    if meta.file_type().is_symlink() {
        return 0;
    }
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0_u64;
    let _ = walk_fd(path, meta, &mut |entry| {
        if entry.same_fs && entry.kind() == FileType::RegularFile {
            total = total.saturating_add(entry.size());
        }
        true
    });
    total
}

pub(super) fn max_dir_mtime_no_follow(path: &Path, meta: &fs::Metadata) -> SystemTime {
    let mut newest = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return newest;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return newest;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p)
            && let Ok(mod_t) = m.modified()
            && mod_t > newest
        {
            newest = mod_t;
        }
    }
    newest
}

pub(super) fn age_exceeds(now: SystemTime, mtime: SystemTime, threshold: Duration) -> bool {
    now.duration_since(mtime).is_ok_and(|age| age > threshold)
}

pub(super) fn age_within(now: SystemTime, mtime: SystemTime, threshold: Duration) -> bool {
    !age_exceeds(now, mtime, threshold)
}

pub(super) fn verify_non_symlink_under_parent(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", child.display()));
    }
    let Some(parent) = child.parent() else {
        return Err(format!("path without parent: {}", child.display()));
    };
    let canon_parent = fs::canonicalize(parent)
        .map_err(|err| format!("canonicalize {}: {err}", parent.display()))?;
    if canon_parent != parent_canon {
        return Err(format!("escaped parent boundary for {}", child.display()));
    }
    Ok(())
}

pub(super) fn remove_verified_entry(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
    apply: bool,
) -> Result<u64, String> {
    verify_non_symlink_under_parent(parent_canon, child, meta)?;
    let bytes = tree_bytes_no_follow(child, meta);
    if apply {
        if meta.is_dir() {
            fs::remove_dir_all(child)
                .map_err(|err| format!("remove directory {}: {err}", child.display()))?;
        } else {
            fs::remove_file(child)
                .map_err(|err| format!("remove file {}: {err}", child.display()))?;
        }
    }
    Ok(bytes)
}
