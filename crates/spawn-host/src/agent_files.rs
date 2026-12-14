//! Descriptor-safe workspace file operations refusing symlinks, FIFOs, and path traversal.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, CWD, Mode, OFlags};
use rustix::io::Errno;

use crate::tree_path::TreePath;

/// Why a file in a workspace was not opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentFileError {
    /// Non-regular file or symlink encountered at the path or a parent directory.
    NotRegular(String),
    /// Unsafe workspace path (absolute, `..`, `.git`, empty).
    Unsafe(String),
    /// Host OS operation failed.
    Failed(String),
}

impl std::fmt::Display for AgentFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRegular(t) | Self::Unsafe(t) | Self::Failed(t) => f.write_str(t),
        }
    }
}

impl std::error::Error for AgentFileError {}

/// A regular file of a workspace, open, with the stat of the descriptor.
#[derive(Debug)]
pub struct Opened {
    /// The open file.
    pub file: File,
    /// Its `fstat`.
    pub metadata: Metadata,
}

fn checked(relative: &TreePath) -> Result<(), AgentFileError> {
    relative
        .is_safe()
        .then_some(())
        .ok_or_else(|| AgentFileError::Unsafe(format!("unsafe path {relative}")))
}

fn existing_parent(
    top: &Path,
    relative: &TreePath,
) -> Result<Option<HeldDirectory>, AgentFileError> {
    match std::fs::symlink_metadata(top) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(AgentFileError::Failed(format!(
                "stat {}: {e}",
                top.display()
            )));
        }
        Ok(_) => {}
    }
    HeldDirectory::walk_parent(top, relative, false).map_err(AgentFileError::NotRegular)
}

fn require_parent(top: &Path, relative: &TreePath) -> Result<HeldDirectory, AgentFileError> {
    HeldDirectory::walk_parent(top, relative, true)
        .map_err(AgentFileError::NotRegular)?
        .ok_or_else(|| AgentFileError::NotRegular(format!("open {}", top.display())))
}

/// Open regular file `relative` under `top` without following symlinks (`Ok(None)` if missing).
pub fn open_regular(top: &Path, relative: &TreePath) -> Result<Option<Opened>, AgentFileError> {
    checked(relative)?;
    let Some(parent) = existing_parent(top, relative)? else {
        return Ok(None);
    };
    let shown = parent.shown.join(OsStr::from_bytes(relative.file_name()));
    let fd = match rustix::fs::openat(
        &parent.fd,
        relative.file_name(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return Err(AgentFileError::NotRegular(format!(
                "{} is a symlink",
                shown.display()
            )));
        }
        Err(e) => {
            return Err(AgentFileError::Failed(format!(
                "open {}: {e}",
                shown.display()
            )));
        }
    };
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|e| AgentFileError::Failed(format!("stat {}: {e}", shown.display())))?;
    if !metadata.is_file() {
        return Err(AgentFileError::NotRegular(format!(
            "{} is not a regular file",
            shown.display()
        )));
    }
    Ok(Some(Opened { file, metadata }))
}

/// Read up to `limit` bytes of regular file `relative` under `top`, returning `(bytes, meta, truncated)`.
pub fn read_regular(
    top: &Path,
    relative: &TreePath,
    limit: u64,
) -> Result<Option<(Vec<u8>, Metadata, bool)>, AgentFileError> {
    let Some(Opened { file, metadata }) = open_regular(top, relative)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    (&file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| AgentFileError::Failed(format!("read {relative}: {e}")))?;
    let more = bytes.len() as u64 > limit;
    bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(Some((bytes, metadata, more)))
}

/// Exclusively create empty file `relative` under `top` (`false` if something already exists).
pub fn create_new(top: &Path, relative: &TreePath) -> Result<bool, AgentFileError> {
    checked(relative)?;
    let parent = require_parent(top, relative)?;
    match rustix::fs::openat(
        &parent.fd,
        relative.file_name(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    ) {
        Ok(_) => Ok(true),
        Err(Errno::EXIST) => Ok(false),
        Err(e) => Err(AgentFileError::Failed(format!("create {relative}: {e}"))),
    }
}

/// What [`create_with`] did. It never removes anything.
#[derive(Debug, PartialEq, Eq)]
pub enum Created {
    /// The file is whole at its name: written, confirmed, and linked.
    Written,
    /// Something is already at this name (target or partial).
    Exists(TreePath),
    /// Partial bytes kept at the partial name after write/confirm/link failure.
    Partial {
        /// Relative path to the leftover partial file.
        partial: TreePath,
        /// Human-readable reason completion or confirmation failed.
        why: String,
    },
    /// Write/confirm failed and the partial name was also taken.
    Unkept {
        /// Human-readable reason the leftover partial bytes could not be kept.
        why: String,
    },
}

/// Create `relative` under `top` via `O_TMPFILE` + sync + `confirm` + `linkat` (never clobbering).
pub fn create_with(
    top: &Path,
    relative: &TreePath,
    marker: &str,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
    confirm: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<Created, AgentFileError> {
    use std::io::{Seek, SeekFrom};
    use std::os::fd::AsRawFd;
    checked(relative)?;
    let mut partial_bytes = relative.as_bytes().to_vec();
    partial_bytes.extend_from_slice(marker.as_bytes());
    let partial = TreePath::from_bytes(partial_bytes);
    checked(&partial)?;
    let parent = require_parent(top, relative)?;
    for name in [relative, &partial] {
        match rustix::fs::statat(&parent.fd, name.file_name(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Ok(Created::Exists(name.clone())),
            Err(Errno::NOENT) => {}
            Err(e) => return Err(AgentFileError::Failed(format!("stat {name}: {e}"))),
        }
    }
    let fd = unnamed_file(&parent).map_err(|e| {
        AgentFileError::Failed(format!(
            "an unnamed file (O_TMPFILE) beside {relative}: {e}; nothing written"
        ))
    })?;
    let mut file = File::from(fd);
    let own = format!("/proc/self/fd/{}", file.as_raw_fd());
    let link = |name: &TreePath| {
        rustix::fs::linkat(
            CWD,
            own.as_str(),
            &parent.fd,
            name.file_name(),
            AtFlags::SYMLINK_FOLLOW,
        )
    };
    let failed = match write(&mut file)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write: {e}"))
        .and_then(|()| {
            file.seek(SeekFrom::Start(0))
                .and_then(|_| confirm(&mut file))
                .map_err(|e| format!("read back: {e}"))
        }) {
        Err(why) => why,
        Ok(()) => match link(relative) {
            Ok(()) => return Ok(Created::Written),
            Err(e) => format!("naming it {relative}: {e}"),
        },
    };
    match link(&partial) {
        Ok(()) => Ok(Created::Partial {
            partial,
            why: failed,
        }),
        Err(e) => Ok(Created::Unkept {
            why: format!("{failed}; and {partial}: {e}"),
        }),
    }
}

#[cfg(target_os = "linux")]
fn unnamed_file(parent: &HeldDirectory) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(
        &parent.fd,
        ".",
        OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
}

#[cfg(not(target_os = "linux"))]
fn unnamed_file(_parent: &HeldDirectory) -> Result<OwnedFd, Errno> {
    Err(Errno::OPNOTSUPP)
}

/// Unlink any existing entry at `relative` under `top` and write `bytes` into a new exclusive regular file.
pub fn replace_with(top: &Path, relative: &TreePath, bytes: &[u8]) -> Result<(), AgentFileError> {
    use std::io::Write;
    checked(relative)?;
    let parent = require_parent(top, relative)?;
    match rustix::fs::unlinkat(&parent.fd, relative.file_name(), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(AgentFileError::Failed(format!("remove {relative}: {e}"))),
    }
    let fd = rustix::fs::openat(
        &parent.fd,
        relative.file_name(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|e| AgentFileError::Failed(format!("create {relative}: {e}")))?;
    File::from(fd)
        .write_all(bytes)
        .map_err(|e| AgentFileError::Failed(format!("write {relative}: {e}")))
}

/// Move `from` to `to` under `top` through held parent directory descriptors.
pub fn rename_within(top: &Path, from: &TreePath, to: &TreePath) -> Result<(), AgentFileError> {
    checked(from)?;
    checked(to)?;
    let Some(source) = existing_parent(top, from)? else {
        return Err(AgentFileError::Failed(format!("{from} does not exist")));
    };
    let target = require_parent(top, to)?;
    rustix::fs::renameat(&source.fd, from.file_name(), &target.fd, to.file_name())
        .map_err(|e| AgentFileError::Failed(format!("move {from} to {to}: {e}")))
}

/// Remove non-directory entry `relative` under `top` without following symlinks.
pub fn remove(top: &Path, relative: &TreePath) -> Result<(), AgentFileError> {
    checked(relative)?;
    let Some(parent) = existing_parent(top, relative)? else {
        return Ok(());
    };
    match rustix::fs::unlinkat(&parent.fd, relative.file_name(), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(AgentFileError::Failed(format!("remove {relative}: {e}"))),
    }
}

/// List entry names (excluding `.` and `..`) of directory `relative` under `top`.
pub fn list(top: &Path, relative: &TreePath) -> Result<Vec<Vec<u8>>, AgentFileError> {
    checked(relative)?;
    let Some(parent) = existing_parent(top, relative)? else {
        return Ok(Vec::new());
    };
    let Some(dir) = parent
        .step_child(relative.file_name(), false)
        .map_err(AgentFileError::NotRegular)?
    else {
        return Ok(Vec::new());
    };
    let failed = |e: Errno| AgentFileError::Failed(format!("list {}: {e}", dir.shown.display()));
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(&dir.fd).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name().to_bytes().to_vec();
        if name != b"." && name != b".." {
            names.push(name);
        }
    }
    Ok(names)
}

struct HeldDirectory {
    fd: OwnedFd,
    shown: PathBuf,
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl HeldDirectory {
    fn open(path: &Path) -> Result<Self, String> {
        let fd = rustix::fs::openat(CWD, path, DIR_FLAGS, Mode::empty())
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        Ok(Self {
            fd,
            shown: path.to_path_buf(),
        })
    }

    fn step_child(&self, name: &[u8], create: bool) -> Result<Option<Self>, String> {
        let shown = self.shown.join(OsStr::from_bytes(name));
        if create {
            match rustix::fs::mkdirat(&self.fd, name, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(format!("create {}: {e}", shown.display())),
            }
        }
        match rustix::fs::openat(&self.fd, name, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => Ok(Some(Self { fd, shown })),
            Err(Errno::NOENT) if !create => Ok(None),
            Err(e) => Err(format!(
                "{}: not a directory of the workspace (a symlink or a file is in the way): {e}",
                shown.display()
            )),
        }
    }

    fn walk_parent(top: &Path, relative: &TreePath, create: bool) -> Result<Option<Self>, String> {
        let mut dir = Self::open(top)?;
        let mut comps: Vec<&[u8]> = relative.components().collect();
        comps.pop();
        for comp in comps {
            let Some(next) = dir.step_child(comp, create)? else {
                return Ok(None);
            };
            dir = next;
        }
        Ok(Some(dir))
    }
}
