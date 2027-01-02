//! Descriptor-pinned `.sources` operations: never follow symlinks below a pinned dir.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use rustix::path::Arg;

pub(super) const SOURCES: &str = ".sources";

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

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

pub(super) fn is_sources_of(root_fd: &OwnedFd, sources: &OwnedFd) -> bool {
    match (
        rustix::fs::statat(root_fd, SOURCES, AtFlags::SYMLINK_NOFOLLOW),
        rustix::fs::fstat(sources),
    ) {
        (Ok(named), Ok(held)) => (named.st_dev, named.st_ino) == (held.st_dev, held.st_ino),
        _ => false,
    }
}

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

fn holds_no_link_at(directory: &OwnedFd) -> bool {
    entry_names(directory).is_ok_and(|names| {
        names.iter().all(|name| {
            match rustix::fs::statat(directory, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
                // Concurrent `git fetch` / auto-gc can remove transient lock or
                // pack files between `readdir` and `statat`; a vanished entry is
                // not a symlink.
                Err(Errno::NOENT) => true,
                Err(_) => false,
                Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Symlink => false,
                    FileType::Directory => {
                        match rustix::fs::openat(
                            directory,
                            name.as_c_str(),
                            DIR_FLAGS,
                            Mode::empty(),
                        ) {
                            Err(Errno::NOENT) => true,
                            Err(_) => false,
                            Ok(child) => holds_no_link_at(&child),
                        }
                    }
                    _ => true,
                },
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn make_bare_mirror(dir: &Path) {
        std::fs::create_dir_all(dir.join("objects/pack")).unwrap();
        std::fs::create_dir_all(dir.join("refs/heads")).unwrap();
        std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    #[test]
    fn mirror_layout_safe_tolerates_vanishing_entries_and_rejects_symlinks() {
        let base = std::env::temp_dir().join(format!("spawn-pinned-toctou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mirror = base.join(".sources/repo.git");
        make_bare_mirror(&mirror);

        let (_, root_fd) = open_canonical_root_dir(&base, false).unwrap();
        let sources_fd = open_sources_dir_at(&root_fd, false).unwrap();
        assert!(mirror_layout_safe_at(&sources_fd, "repo.git"));

        // Transient files & dirs disappearing mid-walk (concurrent git fetch/gc) must succeed.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let pack_dir = mirror.join("objects/pack");
        let churn = std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop_bg.load(Ordering::Relaxed) {
                let f = pack_dir.join(format!("tmp_pack_{i}.lock"));
                let d = pack_dir.join(format!("tmp_dir_{i}"));
                let _ = std::fs::write(&f, b"x");
                let _ = std::fs::create_dir(&d);
                let _ = std::fs::remove_file(&f);
                let _ = std::fs::remove_dir(&d);
                i = i.wrapping_add(1);
            }
        });
        for _ in 0..80 {
            assert!(
                mirror_layout_safe_at(&sources_fd, "repo.git"),
                "transient ENOENT during mirror walk must not reject a clean mirror"
            );
        }
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();

        // Real symlinks anywhere below the mirror must still be rejected.
        std::os::unix::fs::symlink("/etc/hosts", mirror.join("objects/evil")).unwrap();
        assert!(!mirror_layout_safe_at(&sources_fd, "repo.git"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
