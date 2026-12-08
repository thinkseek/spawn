//! Descriptor-safe file cloning and exclusive-copy primitives (`clone_or_copy`,
//! `reflink_file`, `reflink_supported`) used by [`crate::D6Workspace`].
//!
//! All file opens use `O_NOFOLLOW` (`O_DIRECTORY` on parent directories,
//! `O_CREAT | O_EXCL | O_NOFOLLOW` on newly created targets) so symlinks and
//! pre-existing targets are refused without following links or clobbering
//! existing files. On Linux (`ioctl_ficlone`) and Apple targets
//! (`fclonefileat`), clones share extents when the filesystem supports it and
//! fall back to byte copies inside [`clone_or_copy`] otherwise.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

static HAS_UNSUPPORTED_DEVS: AtomicBool = AtomicBool::new(false);
static UNSUPPORTED_CLONE_DEVS: OnceLock<Mutex<HashSet<(u64, u64)>>> = OnceLock::new();

fn unsupported_clone_devs() -> &'static Mutex<HashSet<(u64, u64)>> {
    UNSUPPORTED_CLONE_DEVS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn clone_dev_pair(from: &fs::File, directory: &impl AsFd) -> Option<(u64, u64)> {
    let src_dev = from.metadata().ok()?.dev();
    let dst_stat = rustix::fs::fstat(directory).ok()?;
    #[cfg(target_os = "linux")]
    let dst_dev = dst_stat.st_dev;
    #[cfg(not(target_os = "linux"))]
    let dst_dev = u64::try_from(dst_stat.st_dev).ok()?;
    Some((src_dev, dst_dev))
}

fn is_pair_clone_unsupported(pair: (u64, u64)) -> bool {
    unsupported_clone_devs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&pair)
}

fn mark_pair_clone_unsupported(pair: (u64, u64)) {
    let mut set = unsupported_clone_devs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if set.len() >= 1024 {
        set.clear();
    }
    set.insert(pair);
    HAS_UNSUPPORTED_DEVS.store(true, Ordering::Relaxed);
}

const FILE_MODE: Mode = Mode::RUSR
    .union(Mode::WUSR)
    .union(Mode::RGRP)
    .union(Mode::ROTH);

/// How a file reached its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneKind {
    /// The target shares the source's extents (no data was copied).
    Reflinked,
    /// The file system cannot clone: the bytes were copied.
    Copied,
}

fn unsupported(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, what.to_string())
}

/// Whether a clone error means "this file system cannot clone these":
/// `FICLONE` on Linux, `fclonefileat` on Apple targets.
fn clone_unsupported(errno: Errno) -> bool {
    #[cfg(target_os = "linux")]
    let unsupported = [
        Errno::OPNOTSUPP,
        Errno::NOTTY,
        Errno::XDEV,
        Errno::INVAL,
        Errno::NOSYS,
        Errno::PERM,
    ];
    #[cfg(not(target_os = "linux"))]
    let unsupported = [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::XDEV, Errno::NOSYS];
    unsupported.contains(&errno)
}

/// The new regular file `name` in `directory`, made exclusively (never
/// over an existing name, never through a link), open for reading and
/// writing.
fn create_at(directory: &impl AsFd, name: &OsStr) -> io::Result<fs::File> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(fs::File::from(rustix::fs::openat(
        directory, name, flags, FILE_MODE,
    )?))
}

/// Copy every byte of `from`, from its start whatever its offset, into
/// `to`.
fn copy_from_start(from: &fs::File, to: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::FileExt as _;

    #[cfg(target_os = "linux")]
    {
        let mut in_off = 0_u64;
        let mut out_off = 0_u64;
        loop {
            match rustix::fs::copy_file_range(
                from,
                Some(&mut in_off),
                to,
                Some(&mut out_off),
                1 << 20,
            ) {
                Ok(0) => return Ok(()),
                Ok(_) | Err(Errno::INTR) => {}
                Err(Errno::XDEV | Errno::OPNOTSUPP | Errno::NOSYS | Errno::INVAL)
                    if in_off == 0 =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    thread_local! {
        static COPY_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0_u8; 256 * 1024]);
    }
    COPY_BUF.with(|cell| {
        let mut buffer = cell.borrow_mut();
        let mut at = 0_u64;
        loop {
            let read = from.read_at(&mut buffer, at)?;
            if read == 0 {
                return Ok(());
            }
            to.write_all_at(&buffer[..read], at)?;
            at += u64::try_from(read).unwrap_or(0);
        }
    })
}

/// Clone the open file `from` into the new file `name` of `directory`, by
/// descriptor on both sides: `ioctl(FICLONE)` on Linux, `fclonefileat(2)`
/// on Apple targets. A target that exists is never replaced
/// ([`io::ErrorKind::AlreadyExists`]). When the file system cannot clone,
/// `copy` decides: the bytes are copied into the exclusively made target,
/// or [`io::ErrorKind::Unsupported`] is answered and no target is left.
fn clone_at(
    from: &fs::File,
    directory: &impl AsFd,
    name: &OsStr,
    copy: bool,
) -> io::Result<(fs::File, CloneKind)> {
    let remove = || rustix::fs::unlinkat(directory, name, rustix::fs::AtFlags::empty());
    let src_mtime = from.metadata().ok().and_then(|m| m.modified().ok());
    let skip_clone = copy
        && HAS_UNSUPPORTED_DEVS.load(Ordering::Relaxed)
        && clone_dev_pair(from, directory).is_some_and(is_pair_clone_unsupported);

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if !skip_clone {
            match rustix::fs::fclonefileat(from, directory, name, rustix::fs::CloneFlags::NOFOLLOW)
            {
                Ok(()) => {
                    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                    let opened = rustix::fs::openat(directory, name, flags, Mode::empty());
                    return match opened {
                        Ok(file) => Ok((fs::File::from(file), CloneKind::Reflinked)),
                        Err(error) => {
                            let _ = remove();
                            Err(error.into())
                        }
                    };
                }
                Err(errno) if clone_unsupported(errno) => {
                    if let Some(pair) = clone_dev_pair(from, directory) {
                        mark_pair_clone_unsupported(pair);
                    }
                }
                Err(errno) => return Err(errno.into()),
            }
        }
        if !copy {
            return Err(unsupported("fclonefileat: the volume cannot clone"));
        }
    }
    let to = create_at(directory, name)?;
    #[cfg(target_os = "linux")]
    if !skip_clone {
        match rustix::fs::ioctl_ficlone(&to, from) {
            Ok(()) => {
                if let Some(mtime) = src_mtime
                    && let Err(error) = to.set_times(fs::FileTimes::new().set_modified(mtime))
                {
                    drop(to);
                    let _ = remove();
                    return Err(error);
                }
                return Ok((to, CloneKind::Reflinked));
            }
            Err(errno) if clone_unsupported(errno) && copy => {
                if let Some(pair) = clone_dev_pair(from, directory) {
                    mark_pair_clone_unsupported(pair);
                }
            }
            Err(errno) => {
                if clone_unsupported(errno)
                    && let Some(pair) = clone_dev_pair(from, directory)
                {
                    mark_pair_clone_unsupported(pair);
                }
                drop(to);
                let _ = remove();
                return Err(if clone_unsupported(errno) {
                    unsupported(format!("FICLONE: {errno}"))
                } else {
                    errno.into()
                });
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
    let _ = skip_clone;
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
    if !copy {
        drop(to);
        let _ = remove();
        return Err(unsupported("no copy-on-write clone on this OS"));
    }
    match copy_from_start(from, &to) {
        Ok(()) => {
            if let Some(mtime) = src_mtime
                && let Err(error) = to.set_times(fs::FileTimes::new().set_modified(mtime))
            {
                drop(to);
                let _ = remove();
                return Err(error);
            }
            Ok((to, CloneKind::Copied))
        }
        Err(error) => {
            drop(to);
            let _ = remove();
            Err(error)
        }
    }
}

struct DirFd(OwnedFd);

impl DirFd {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Self(rustix::fs::open(
            path,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?))
    }
}

/// `source`, open for reading without following a link at its name and
/// without blocking on a FIFO, and the directory `target` goes in, open by
/// descriptor, with `target`'s last component.
fn open_pair<'t>(source: &Path, target: &'t Path) -> io::Result<(fs::File, DirFd, &'t OsStr)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let from = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::other(format!("{} names no file", target.display())))?;
    Ok((from, DirFd::open(parent)?, name))
}

/// Clone `source` into the new file `target` (which must not exist) so the
/// two share their data extents until either is written. A file system that
/// cannot clone answers [`io::ErrorKind::Unsupported`] and leaves no target.
pub fn reflink_file(source: &Path, target: &Path) -> io::Result<()> {
    let (from, directory, name) = open_pair(source, target)?;
    clone_at(&from, &directory.0, name, false).map(drop)
}

/// [`reflink_file`], or a copy (into an exclusively made target) when the
/// file system cannot clone.
pub fn clone_or_copy(source: &Path, target: &Path) -> io::Result<CloneKind> {
    let (from, directory, name) = open_pair(source, target)?;
    clone_at(&from, &directory.0, name, true).map(|(_, kind)| kind)
}

/// A name no other call of this process uses: `<pid>-<n>`.
pub(crate) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Whether files in `directory` can be cloned copy-on-write: a probe file
/// (larger than btrfs's inline-extent limit) is cloned there and both are
/// removed.
pub fn reflink_supported(directory: &Path) -> bool {
    let suffix = unique_suffix();
    let source = directory.join(format!(".reflink-probe-{suffix}"));
    let target = directory.join(format!(".reflink-probe-{suffix}.clone"));
    let probed = fs::write(&source, vec![0x5a_u8; 16 * 1024])
        .and_then(|()| reflink_file(&source, &target))
        .is_ok();
    let _ = fs::remove_file(&target);
    let _ = fs::remove_file(&source);
    probed
}

#[cfg(test)]
mod tests {
    use super::{CloneKind, clone_or_copy, reflink_file, reflink_supported};
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "spawn-reflink-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn noise(seed: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from((seed.wrapping_mul(31) + i) % 251).expect("u8"))
            .collect()
    }

    #[test]
    fn reflink_refuses_an_existing_target() {
        let base = TempDir::new("existing");
        let source = base.0.join("a");
        let target = base.0.join("b");
        fs::write(&source, noise(2, 70_000)).expect("write");
        fs::write(&target, "taken").expect("write");
        assert!(reflink_file(&source, &target).is_err());
        assert_eq!(fs::read_to_string(&target).expect("read"), "taken");
        if reflink_supported(&base.0) {
            fs::remove_file(&target).expect("remove");
            reflink_file(&source, &target).expect("clone");
            assert_eq!(fs::read(&target).expect("read"), noise(2, 70_000));
        }
    }

    #[test]
    fn clone_or_copy_preserves_readonly_source_and_refuses_existing_target() {
        let base = TempDir::new("readonly");
        let source = base.0.join("blob");
        let target = base.0.join("file");
        let payload = noise(6, 70_000);
        fs::write(&source, &payload).expect("write");
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).expect("chmod");
        let kind = clone_or_copy(&source, &target).expect("clone");
        if reflink_supported(&base.0) {
            assert_eq!(kind, CloneKind::Reflinked);
        }
        assert_eq!(fs::read(&target).expect("read"), payload);
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        fs::File::open(&target)
            .expect("open")
            .set_times(fs::FileTimes::new().set_modified(then))
            .expect("set times");
        let meta = fs::metadata(&target).expect("stat");
        assert_eq!(meta.mode() & 0o777, 0o755);
        assert_eq!(meta.modified().expect("mtime"), then);
        let existing = clone_or_copy(&source, &target).expect_err("target exists");
        assert_eq!(existing.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).expect("read"), payload);
    }

    #[test]
    fn clone_or_copy_refuses_symlink_source_and_target() {
        let base = TempDir::new("symlinks");
        let real = base.0.join("real");
        let link_src = base.0.join("link_src");
        let victim = base.0.join("victim");
        let link_dst = base.0.join("link_dst");
        fs::write(&real, b"real").expect("write real");
        fs::write(&victim, b"keep").expect("write victim");
        symlink(&real, &link_src).expect("symlink src");
        symlink(&victim, &link_dst).expect("symlink dst");

        assert!(clone_or_copy(&link_src, &base.0.join("out")).is_err());
        assert!(clone_or_copy(&real, &link_dst).is_err());
        assert_eq!(fs::read_to_string(&victim).expect("read victim"), "keep");
    }

    #[test]
    fn clone_or_copy_preserves_source_mtime() {
        let base = TempDir::new("mtime");
        let source = base.0.join("source");
        let target = base.0.join("target");
        fs::write(&source, noise(9, 70_000)).expect("write source");
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .expect("open source")
            .set_times(fs::FileTimes::new().set_modified(then))
            .expect("set mtime");

        clone_or_copy(&source, &target).expect("clone_or_copy");
        assert_eq!(
            fs::metadata(&target)
                .expect("stat")
                .modified()
                .expect("mtime"),
            then
        );

        if reflink_supported(&base.0) {
            let target2 = base.0.join("target2");
            reflink_file(&source, &target2).expect("reflink_file");
            assert_eq!(
                fs::metadata(&target2)
                    .expect("stat2")
                    .modified()
                    .expect("mtime2"),
                then
            );
        }
    }
}

/// Zero-config warm `target/` cache (`cow-full` / `ext4-3p-ro`).
pub(crate) mod target_cache {
    /// Zero-config, fail-closed warm `target/` cache under `<root>/.d6/target-cache`.
    ///
    /// Automatically selects extent/inode sharing via kernel reflink probing (`reflink_supported`),
    /// with ZERO environment-variable switches:
    /// - CoW volumes (Btrfs/APFS): harvests clean workspace `target/` and seeds mounts via
    ///   `reflink_file` ONLY + `changed_paths` mtime touch.
    /// - Non-CoW volumes (`ext4`): strips workspace crates/incremental/bins, freezes 3rd-party
    ///   `deps/` and `build/` to `0444`/`0555`, and seeds mounts via read-only hardlinks + writable `.fingerprint/`.
    use std::collections::HashSet;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    use spawn_cas::{Digest, is_valid_entry_name, sha256_of};

    use super::{clone_or_copy, reflink_file, reflink_supported};
    use crate::cas_merkle::CasMerkleStore;
    use crate::process::open_lock_nofollow;
    use crate::root::canonical_root;

    const D6_META_DIR: &str = ".d6";
    const TARGET_CACHE_SUBDIR: &str = "target-cache";
    const MODE_FILE: &str = ".mode";
    const BASE_TREE_FILE: &str = ".base-tree";
    const MODE_COW_FULL: &str = "cow-full";
    const MODE_EXT4_3P_RO: &str = "ext4-3p-ro";
    const MAX_WARM_TARGET_CACHES: usize = 2;
    const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_DEPINFO_BYTES: u64 = 4 * 1024 * 1024;
    const STALE_STAGE_MAX_AGE: Duration = Duration::from_hours(1);

    static CACHE_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone, Copy)]
    enum FilePermPolicy {
        Keep,
        MakeWritable,
        FreezeRo,
    }

    /// Harvest `<ws>/target` via O(1) `rename` into `<root>/.d6/target-cache/<key>` on unmount.
    pub(crate) fn harvest_warm_target(
        root: &Path,
        locks_dir: &Path,
        ws: &Path,
        head_tree: &Digest,
        is_clean_cow: impl FnOnce() -> bool,
    ) -> bool {
        let ws_target = ws.join("target");
        let Ok(target_meta) = fs::symlink_metadata(&ws_target) else {
            return false;
        };
        if target_meta.file_type().is_symlink()
            || !target_meta.is_dir()
            || !has_dir_nofollow(&ws_target.join("debug").join("deps"))
        {
            return false;
        }
        let Some(key) = workspace_cache_key(ws) else {
            return false;
        };
        let cache_root = root.join(D6_META_DIR).join(TARGET_CACHE_SUBDIR);
        if fs::create_dir_all(&cache_root).is_err() {
            return false;
        }
        let Ok(cr_meta) = fs::symlink_metadata(&cache_root) else {
            return false;
        };
        if cr_meta.file_type().is_symlink() || cr_meta.dev() != target_meta.dev() {
            return false;
        }
        let cache_dir = cache_root.join(&key);
        if fs::symlink_metadata(&cache_dir).is_ok() {
            return false;
        }
        let Some(_lock) = try_lock_key(locks_dir, &key, true) else {
            return false;
        };
        if fs::symlink_metadata(&cache_dir).is_ok() {
            return false;
        }

        let cow = reflink_supported(root);
        if cow && !is_clean_cow() {
            return false;
        }
        let ws_pkgs = if cow {
            HashSet::new()
        } else {
            discover_workspace_packages(ws)
        };
        if !cow && ws_pkgs.is_empty() {
            return false;
        }

        let stage_dir = cache_root.join(format!(
            ".stage-{}-{}",
            std::process::id(),
            CACHE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let staged_target = stage_dir.join("target");
        if fs::create_dir(&stage_dir).is_err()
            || fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o755)).is_err()
            || fs::rename(&ws_target, &staged_target).is_err()
        {
            remove_tree_forced(&stage_dir);
            return false;
        }

        let ok = if cow {
            prepare_cow_full(&stage_dir, &staged_target, head_tree)
        } else {
            prepare_ext4_3p_ro(&stage_dir, &staged_target, ws, &ws_pkgs)
        };
        if !ok || fs::rename(&stage_dir, &cache_dir).is_err() {
            remove_tree_forced(&stage_dir);
            return false;
        }
        prune_old_target_caches(&cache_root, locks_dir, &key);
        true
    }

    /// Seed `<staged>/target` from `<root>/.d6/target-cache/<key>`; fails closed with zero byte-copies.
    pub(crate) fn seed_warm_target(
        root: &Path,
        locks_dir: &Path,
        store: &CasMerkleStore,
        staged: &Path,
        head_tree: &Digest,
    ) -> bool {
        seed_warm_target_checked(root, locks_dir, store, staged, head_tree)
            .is_ok_and(|seeded| seeded)
    }

    /// Seed `<staged>/target` from `<root>/.d6/target-cache/<key>`, returning a diagnostic reason on skip/failure.
    pub(crate) fn seed_warm_target_checked(
        root: &Path,
        locks_dir: &Path,
        store: &CasMerkleStore,
        staged: &Path,
        head_tree: &Digest,
    ) -> Result<bool, &'static str> {
        let staged_target = staged.join("target");
        if fs::symlink_metadata(&staged_target).is_ok() {
            return Err("target_exists");
        }
        let Some(key) = workspace_cache_key(staged) else {
            return Err("no_key");
        };
        let cache_dir = root.join(D6_META_DIR).join(TARGET_CACHE_SUBDIR).join(&key);
        let (Ok(c_meta), Ok(s_meta)) = (
            fs::symlink_metadata(&cache_dir),
            fs::symlink_metadata(staged),
        ) else {
            return Err("no_cache_dir");
        };
        if c_meta.file_type().is_symlink() || !c_meta.is_dir() || c_meta.dev() != s_meta.dev() {
            return Err("dev_mismatch");
        }
        let Some(_lock) = try_lock_key(locks_dir, &key, false) else {
            return Err("lock_busy");
        };
        let Some(mode) = read_regular_trimmed(&cache_dir.join(MODE_FILE), 64) else {
            return Err("missing_mode");
        };
        let cached_target = cache_dir.join("target");
        if !has_dir_nofollow(&cached_target) {
            return Err("missing_cached_target");
        }

        let res = match mode.as_str() {
            MODE_COW_FULL => {
                if !reflink_supported(staged) {
                    Err("cow_unsupported")
                } else if let Some(base) =
                    read_regular_trimmed(&cache_dir.join(BASE_TREE_FILE), 256)
                        .and_then(|hex| Digest::parse(&hex).ok())
                {
                    if copy_tree_with(&cached_target, &staged_target, &|src, dst, m| {
                        reflink_file(src, dst).is_ok()
                            && set_mode(dst, m.permissions().mode() & 0o777)
                    }) && touch_changed_paths(store, staged, &base, head_tree)
                    {
                        Ok(true)
                    } else {
                        Err("cow_seed_failed")
                    }
                } else {
                    Err("cow_missing_base")
                }
            }
            MODE_EXT4_3P_RO => {
                if seed_ext4_3p_ro(&cached_target, &staged_target) {
                    Ok(true)
                } else {
                    Err("ext4_seed_failed")
                }
            }
            _ => Err("unknown_mode"),
        };
        if res.is_err() {
            remove_tree_forced(&staged_target);
        }
        res
    }

    fn prepare_cow_full(stage_dir: &Path, staged_target: &Path, head_tree: &Digest) -> bool {
        remove_tree_forced(&staged_target.join("debug").join("incremental"));
        let _ = fs::remove_file(staged_target.join("debug").join(".cargo-lock"));
        sanitize_tree_modes(staged_target, FilePermPolicy::Keep)
            && fs::write(stage_dir.join(MODE_FILE), format!("{MODE_COW_FULL}\n")).is_ok()
            && fs::write(stage_dir.join(BASE_TREE_FILE), format!("{head_tree}\n")).is_ok()
    }

    fn prepare_ext4_3p_ro(
        stage_dir: &Path,
        staged_target: &Path,
        ws: &Path,
        ws_pkgs: &HashSet<String>,
    ) -> bool {
        let debug_dir = staged_target.join("debug");
        if !retain_dir_entries(
            staged_target,
            &["debug", ".rustc_info.json", "CACHEDIR.TAG"],
        ) || !has_dir_nofollow(&debug_dir)
            || !retain_dir_entries(&debug_dir, &["deps", "build", ".fingerprint"])
        {
            return false;
        }
        let mut ws_hashes = HashSet::new();
        let fp_dir = debug_dir.join(".fingerprint");
        let deps_dir = debug_dir.join("deps");
        let build_dir = debug_dir.join("build");
        has_dir_nofollow(&deps_dir)
            && collect_depinfo_ws_hashes(&deps_dir, &ws_depinfo_prefixes(ws), &mut ws_hashes)
            && prune_fingerprints(&fp_dir, ws_pkgs, &mut ws_hashes)
            && prune_and_freeze_deps(&deps_dir, &ws_hashes)
            && prune_and_freeze_build(&build_dir, ws_pkgs, &ws_hashes)
            && fs::write(stage_dir.join(MODE_FILE), format!("{MODE_EXT4_3P_RO}\n")).is_ok()
    }

    fn seed_ext4_3p_ro(cached_target: &Path, staged_target: &Path) -> bool {
        let c_debug = cached_target.join("debug");
        let (c_deps, c_fp, c_build) = (
            c_debug.join("deps"),
            c_debug.join(".fingerprint"),
            c_debug.join("build"),
        );
        if !has_dir_nofollow(&c_deps) || !has_dir_nofollow(&c_fp) {
            return false;
        }
        let s_debug = staged_target.join("debug");
        let (s_deps, s_fp, s_build) = (
            s_debug.join("deps"),
            s_debug.join(".fingerprint"),
            s_debug.join("build"),
        );
        if fs::create_dir(staged_target).is_err()
            || !set_mode(staged_target, 0o755)
            || fs::create_dir(&s_debug).is_err()
            || !set_mode(&s_debug, 0o755)
        {
            return false;
        }
        for marker in [".rustc_info.json", "CACHEDIR.TAG"] {
            let src = cached_target.join(marker);
            let dst = staged_target.join(marker);
            if let Ok(m) = fs::symlink_metadata(&src)
                && m.file_type().is_file()
                && (clone_or_copy(&src, &dst).is_err() || !set_mode(&dst, 0o644))
            {
                return false;
            }
        }
        let fp_ok = copy_tree_with(&c_fp, &s_fp, &|src, dst, m| {
            clone_or_copy(src, dst).is_ok()
                && set_mode(dst, (m.permissions().mode() & 0o777) | 0o200)
        });
        let hl = |src: &Path, dst: &Path, m: &fs::Metadata| {
            (m.permissions().mode() & 0o222) == 0 && fs::hard_link(src, dst).is_ok()
        };
        fp_ok
            && copy_tree_with(&c_deps, &s_deps, &hl)
            && (!has_dir_nofollow(&c_build) || copy_tree_with(&c_build, &s_build, &hl))
    }

    fn copy_tree_with(
        src_dir: &Path,
        dst_dir: &Path,
        file_op: &impl Fn(&Path, &Path, &fs::Metadata) -> bool,
    ) -> bool {
        if fs::create_dir(dst_dir).is_err() || !set_mode(dst_dir, 0o755) {
            return false;
        }
        let Ok(entries) = fs::read_dir(src_dir) else {
            return false;
        };
        for entry_res in entries {
            let Ok(entry) = entry_res else { return false };
            let (src, dst) = (entry.path(), dst_dir.join(entry.file_name()));
            let Ok(meta) = fs::symlink_metadata(&src) else {
                return false;
            };
            if meta.file_type().is_dir() {
                if !copy_tree_with(&src, &dst, file_op) {
                    return false;
                }
            } else if !meta.file_type().is_file() || !file_op(&src, &dst, &meta) {
                return false;
            }
        }
        true
    }

    fn touch_changed_paths(
        store: &CasMerkleStore,
        staged: &Path,
        base: &Digest,
        head: &Digest,
    ) -> bool {
        if base == head {
            return true;
        }
        let Ok(changed) = store.changed_paths(base, head) else {
            return false;
        };
        let now = SystemTime::now();
        for tp in changed {
            if !tp.components().all(is_valid_entry_name) {
                return false;
            }
            let path = staged.join(tp.as_path());
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let file = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .or_else(|err| {
                    if err.kind() == std::io::ErrorKind::PermissionDenied {
                        fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                            .open(&path)
                    } else {
                        Err(err)
                    }
                });
            let Ok(file) = file else {
                return false;
            };
            if file
                .set_times(fs::FileTimes::new().set_modified(now))
                .is_err()
            {
                return false;
            }
        }
        true
    }

    fn retain_dir_entries(dir: &Path, keep: &[&str]) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !keep.contains(&name.to_string_lossy().as_ref()) {
                remove_tree_forced(&entry.path());
            }
        }
        true
    }

    fn prune_fingerprints(
        fp_dir: &Path,
        ws_pkgs: &HashSet<String>,
        ws_hashes: &mut HashSet<String>,
    ) -> bool {
        let Ok(entries) = fs::read_dir(fp_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                remove_tree_forced(&path);
                continue;
            }
            match split_pkg_hash(&name.to_string_lossy()) {
                Some((pkg, hash)) if is_workspace_pkg(ws_pkgs, pkg) || ws_hashes.contains(hash) => {
                    ws_hashes.insert(hash.to_string());
                    remove_tree_forced(&path);
                }
                Some(_) => {
                    if !sanitize_tree_modes(&path, FilePermPolicy::MakeWritable) {
                        return false;
                    }
                }
                None => remove_tree_forced(&path),
            }
        }
        true
    }

    fn depinfo_touches_workspace(text: &str, prefixes: &[String]) -> bool {
        let token_touches_ws = |tok: &str| {
            if tok.is_empty() {
                return false;
            }
            if !tok.starts_with('/') {
                return true;
            }
            prefixes
                .iter()
                .any(|p| tok.starts_with(p) && !tok.starts_with(&format!("{p}target/")))
        };
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((_, rhs)) = line.split_once(": ") {
                if rhs.split_whitespace().any(token_touches_ws) {
                    return true;
                }
            } else if let Some(target) = line.strip_suffix(':')
                && token_touches_ws(target.trim())
            {
                return true;
            }
        }
        false
    }

    fn collect_depinfo_ws_hashes(
        deps_dir: &Path,
        prefixes: &[String],
        ws_hashes: &mut HashSet<String>,
    ) -> bool {
        let Ok(entries) = fs::read_dir(deps_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() || path.extension().and_then(|e| e.to_str()) != Some("d")
            {
                continue;
            }
            let Some(bytes) = read_regular_bytes(&path, MAX_DEPINFO_BYTES) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            if depinfo_touches_workspace(&text, prefixes)
                && let Some((_, hash)) = dep_filename_hash(&entry.file_name().to_string_lossy())
            {
                ws_hashes.insert(hash.to_string());
            }
        }
        true
    }

    fn prune_and_freeze_deps(deps_dir: &Path, ws_hashes: &HashSet<String>) -> bool {
        let Ok(entries) = fs::read_dir(deps_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                remove_tree_forced(&path);
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Some((_, hash)) = dep_filename_hash(&name_str) else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if ws_hashes.contains(hash) {
                let _ = fs::remove_file(&path);
                continue;
            }
            let ro = if meta.permissions().mode() & 0o111 != 0 {
                0o555
            } else {
                0o444
            };
            if !set_mode(&path, ro) {
                return false;
            }
        }
        true
    }

    fn prune_and_freeze_build(
        build_dir: &Path,
        ws_pkgs: &HashSet<String>,
        ws_hashes: &HashSet<String>,
    ) -> bool {
        if fs::symlink_metadata(build_dir).is_err() {
            return true;
        }
        if !has_dir_nofollow(build_dir) {
            remove_tree_forced(build_dir);
            return true;
        }
        let Ok(entries) = fs::read_dir(build_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let keep = !meta.file_type().is_symlink()
                && meta.is_dir()
                && split_pkg_hash(&entry.file_name().to_string_lossy()).is_some_and(
                    |(pkg, hash)| !is_workspace_pkg(ws_pkgs, pkg) && !ws_hashes.contains(hash),
                );
            if !keep {
                remove_tree_forced(&path);
            } else if !sanitize_tree_modes(&path, FilePermPolicy::FreezeRo) {
                return false;
            }
        }
        true
    }

    fn sanitize_tree_modes(dir: &Path, policy: FilePermPolicy) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.file_type().is_dir() {
                if !set_mode(&path, 0o755) || !sanitize_tree_modes(&path, policy) {
                    return false;
                }
            } else if meta.file_type().is_file() {
                let cur = meta.permissions().mode();
                let target = match policy {
                    FilePermPolicy::Keep => continue,
                    FilePermPolicy::MakeWritable => (cur & 0o777) | 0o200,
                    FilePermPolicy::FreezeRo => {
                        if cur & 0o111 != 0 {
                            0o555
                        } else {
                            0o444
                        }
                    }
                };
                if !set_mode(&path, target) {
                    return false;
                }
            } else {
                let _ = fs::remove_file(&path);
            }
        }
        true
    }

    fn workspace_cache_key(ws: &Path) -> Option<String> {
        let lock = read_regular_bytes(&ws.join("Cargo.lock"), MAX_MANIFEST_BYTES)?;
        let toml = read_regular_bytes(&ws.join("Cargo.toml"), MAX_MANIFEST_BYTES)?;
        let mut combined = Vec::with_capacity(lock.len() + 1 + toml.len());
        combined.extend_from_slice(&lock);
        combined.push(0);
        combined.extend_from_slice(&toml);
        Some(sha256_of(&combined).hex().to_string())
    }

    fn discover_workspace_packages(ws: &Path) -> HashSet<String> {
        let mut pkgs = HashSet::new();
        let Some(root_toml) = read_regular_trimmed(&ws.join("Cargo.toml"), MAX_MANIFEST_BYTES)
        else {
            return pkgs;
        };
        if let Some(name) = parse_package_name(&root_toml) {
            pkgs.insert(name);
        }
        for member in parse_workspace_members(&root_toml) {
            if member == "." {
                continue;
            }
            if let Some(prefix) = member.strip_suffix("/*") {
                let Some(parent) = resolve_safe_rel_dir(ws, prefix) else {
                    continue;
                };
                if let Ok(entries) = fs::read_dir(parent) {
                    for sub in entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| has_dir_nofollow(p))
                    {
                        if let Some(t) =
                            read_regular_trimmed(&sub.join("Cargo.toml"), MAX_MANIFEST_BYTES)
                            && let Some(name) = parse_package_name(&t)
                        {
                            pkgs.insert(name);
                        }
                    }
                }
            } else if let Some(dir) = resolve_safe_rel_dir(ws, &member)
                && has_dir_nofollow(&dir)
                && let Some(t) = read_regular_trimmed(&dir.join("Cargo.toml"), MAX_MANIFEST_BYTES)
                && let Some(name) = parse_package_name(&t)
            {
                pkgs.insert(name);
            }
        }
        pkgs
    }

    fn resolve_safe_rel_dir(ws: &Path, rel: &str) -> Option<PathBuf> {
        if rel.is_empty() || rel.starts_with('/') {
            return None;
        }
        let mut out = ws.to_path_buf();
        for seg in rel.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg == ".git" {
                return None;
            }
            out.push(seg);
            if fs::symlink_metadata(&out)
                .ok()
                .is_some_and(|m| m.file_type().is_symlink())
            {
                return None;
            }
        }
        Some(out)
    }

    fn parse_package_name(toml: &str) -> Option<String> {
        let mut section = String::new();
        for raw in toml.lines() {
            let line = strip_toml_comment(raw).trim();
            if let Some(hdr) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = hdr.trim().to_string();
            } else if section == "package"
                && let Some(rhs) = line
                    .strip_prefix("name")
                    .and_then(|v| v.trim_start().strip_prefix('='))
            {
                return extract_quoted_strings(rhs).into_iter().next();
            }
        }
        None
    }

    fn parse_workspace_members(toml: &str) -> Vec<String> {
        let (mut section, mut in_members, mut buf) = (String::new(), false, String::new());
        for raw in toml.lines() {
            let line = strip_toml_comment(raw).trim();
            if !in_members
                && let Some(hdr) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            {
                section = hdr.trim().to_string();
            } else if section == "workspace" && !in_members {
                if let Some(rhs) = line
                    .strip_prefix("members")
                    .and_then(|v| v.trim_start().strip_prefix('='))
                {
                    buf.push_str(rhs);
                    if rhs.contains(']') {
                        break;
                    }
                    in_members = true;
                }
            } else if in_members {
                buf.push(' ');
                buf.push_str(line);
                if line.contains(']') {
                    break;
                }
            }
        }
        extract_quoted_strings(&buf)
    }

    fn strip_toml_comment(line: &str) -> &str {
        let (mut quote, bytes, mut i) = (None, line.as_bytes(), 0);
        while i < bytes.len() {
            match (quote, bytes[i]) {
                (None, b'"' | b'\'') => quote = Some(bytes[i]),
                (Some(b'"'), b'\\') => i += 1,
                (Some(q), c) if q == c => quote = None,
                (None, b'#') => return &line[..i],
                _ => {}
            }
            i += 1;
        }
        line
    }

    fn extract_quoted_strings(s: &str) -> Vec<String> {
        let (mut out, mut rest) = (Vec::new(), s);
        while let Some(idx) = rest.find(['"', '\'']) {
            let q = char::from(rest.as_bytes()[idx]);
            rest = &rest[idx + 1..];
            let Some(end) = rest.find(q) else { break };
            out.push(rest[..end].to_string());
            rest = &rest[end + 1..];
        }
        out
    }

    fn is_workspace_pkg(ws_pkgs: &HashSet<String>, pkg: &str) -> bool {
        ws_pkgs.contains(pkg) || ws_pkgs.iter().any(|p| p.replace('-', "_") == pkg)
    }

    fn split_pkg_hash(name: &str) -> Option<(&str, &str)> {
        let (pkg, hash) = name.rsplit_once('-')?;
        (!pkg.is_empty()
            && hash.len() == 16
            && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some((pkg, hash))
    }

    fn dep_filename_hash(name: &str) -> Option<(&str, &str)> {
        split_pkg_hash(name.split('.').next().unwrap_or(name))
    }

    fn ws_depinfo_prefixes(ws: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for p in [ws.to_path_buf(), canonical_root(ws)] {
            let mut s = p.to_string_lossy().into_owned();
            if !s.ends_with('/') {
                s.push('/');
            }
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    fn prune_old_target_caches(cache_root: &Path, locks_dir: &Path, current_key: &str) {
        let now = SystemTime::now();
        let Ok(entries) = fs::read_dir(cache_root) else {
            return;
        };
        let mut live: Vec<(String, PathBuf, SystemTime)> = Vec::new();
        for entry in entries.flatten() {
            let (name_str, path) = (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            );
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if name_str.starts_with(".stage-") {
                if now.duration_since(mtime).unwrap_or_default() > STALE_STAGE_MAX_AGE {
                    remove_tree_forced(&path);
                }
            } else if !name_str.starts_with('.') && !meta.file_type().is_symlink() && meta.is_dir()
            {
                live.push((name_str, path, mtime));
            }
        }
        live.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
        for (key, path, _) in live.into_iter().skip(MAX_WARM_TARGET_CACHES) {
            if key != current_key && try_lock_key(locks_dir, &key, true).is_some() {
                remove_tree_forced(&path);
            }
        }
    }

    fn try_lock_key(locks_dir: &Path, key: &str, exclusive: bool) -> Option<fs::File> {
        fs::create_dir_all(locks_dir).ok()?;
        let file = open_lock_nofollow(&locks_dir.join(format!("target-cache-{key}.lock"))).ok()?;
        let res = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        res.ok().map(|()| file)
    }

    fn read_regular_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() || meta.len() > max_bytes {
            return None;
        }
        let mut buf = Vec::with_capacity(usize::try_from(meta.len()).ok()?);
        (&mut file).take(max_bytes + 1).read_to_end(&mut buf).ok()?;
        (u64::try_from(buf.len()).ok()? <= max_bytes).then_some(buf)
    }

    fn read_regular_trimmed(path: &Path, max_bytes: u64) -> Option<String> {
        String::from_utf8(read_regular_bytes(path, max_bytes)?)
            .ok()
            .map(|s| s.trim().to_string())
    }

    fn set_mode(path: &Path, mode: u32) -> bool {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).is_ok()
    }

    fn has_dir_nofollow(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
    }

    /// Remove a file, symlink, or directory tree (even with `0444` files or read-only dirs).
    pub(crate) fn remove_tree_forced(dir: &Path) {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = fs::remove_file(dir);
            return;
        }
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(m) = fs::symlink_metadata(&d)
                && m.is_dir()
                && !m.file_type().is_symlink()
            {
                let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
                if let Ok(entries) = fs::read_dir(&d) {
                    stack.extend(entries.flatten().map(|e| e.path()));
                }
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::cas_merkle::{InMemoryRefLedger, format_commit_body};
        use crate::d6_workspace::D6Workspace;
        use spawn_cas::{Snapshot, Tree, TreeEntry};
        use spawn_core::id::BranchName;
        use spawn_core::port::{Commit, WorkspaceStore};
        use std::os::unix::fs::symlink;
        use std::sync::Arc;

        struct ScratchDir(PathBuf);
        impl ScratchDir {
            fn new(label: &str) -> Self {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let dir = std::env::temp_dir().join(format!(
                    "spawn-tcache-{label}-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                remove_tree_forced(&dir);
                fs::create_dir_all(&dir).expect("mkdir");
                Self(canonical_root(&dir))
            }
        }
        impl Drop for ScratchDir {
            fn drop(&mut self) {
                remove_tree_forced(&self.0);
            }
        }

        fn write_sample_repo(dir: &Path, lock_rev: &str) {
            fs::create_dir_all(dir.join("crates/app-one/src")).expect("mkdir app");
            fs::write(
                dir.join("Cargo.toml"),
                "[workspace]\nmembers = [\n  \"crates/app-one\",\n]\n",
            )
            .expect("toml");
            fs::write(
                dir.join("crates/app-one/Cargo.toml"),
                "[package]\nname = \"app-one\"\nversion = \"0.1.0\"\n",
            )
            .expect("app");
            fs::write(
                dir.join("Cargo.lock"),
                format!("version = 4\nrev = \"{lock_rev}\"\n"),
            )
            .expect("lock");
            fs::write(
                dir.join("crates/app-one/src/lib.rs"),
                "pub fn v() -> u8 { 1 }\n",
            )
            .expect("lib");
        }

        fn populate_fake_target(ws: &Path) {
            let d = ws.join("target/debug");
            for sub in [
                "deps",
                "build/serde-0123456789abcdef/out",
                "build/app-one-fedcba9876543210",
                ".fingerprint/serde-0123456789abcdef",
                ".fingerprint/app-one-fedcba9876543210",
                ".fingerprint/app-one-1111222233334444",
                ".fingerprint/custom_path-9999aaaabbbbcccc",
                "incremental/inc1",
            ] {
                fs::create_dir_all(d.join(sub)).expect("mkdir");
            }
            fs::write(ws.join("target/.rustc_info.json"), "{}").expect("info");
            fs::write(d.join("app-one"), b"bin").expect("bin");
            fs::write(d.join("deps/libserde-0123456789abcdef.rlib"), b"serde").expect("3p");
            fs::write(
                d.join("deps/serde-0123456789abcdef.d"),
                format!(
                    "{}/target/debug/deps/serde-0123456789abcdef.d: /cargo/registry/src/serde/src/lib.rs {}/target/debug/build/serde-0123456789abcdef/out/gen.rs\n",
                    ws.display(),
                    ws.display()
                ),
            )
            .expect("3p d");
            fs::write(d.join("deps/libapp_one-fedcba9876543210.rlib"), b"app").expect("ws rlib");
            fs::write(d.join("deps/integ_test-1111222233334444"), b"testbin").expect("ws test");
            fs::write(d.join("deps/rel_integ-aabbccdd11223344"), b"reltest").expect("rel test");
            fs::write(
                d.join("deps/rel_integ-aabbccdd11223344.d"),
                "/tmp/target/debug/deps/rel_integ-aabbccdd11223344: crates/app-one/tests/rel_integ.rs\n\ncrates/app-one/tests/rel_integ.rs:\n",
            )
            .expect("rel d");
            fs::write(
                d.join("deps/custom_path-9999aaaabbbbcccc.d"),
                format!("{}/crates/app-one/src/lib.rs:\n", ws.display()),
            )
            .expect("path d");
            fs::write(
                d.join("deps/libcustom_path-9999aaaabbbbcccc.rlib"),
                b"pathdep",
            )
            .expect("path rlib");
            fs::write(d.join("build/serde-0123456789abcdef/out/gen.rs"), b"// gen")
                .expect("3p build");
            fs::write(d.join("build/app-one-fedcba9876543210/out"), b"ws-build").expect("ws build");
            fs::write(
                d.join(".fingerprint/serde-0123456789abcdef/invoked.timestamp"),
                b"ts",
            )
            .expect("3p fp");
            fs::write(d.join(".fingerprint/app-one-fedcba9876543210/lib"), b"ws").expect("ws fp");
            fs::write(
                d.join(".fingerprint/custom_path-9999aaaabbbbcccc/lib"),
                b"pathfp",
            )
            .expect("path fp");
            symlink("/etc/passwd", d.join("deps/evil-symlink")).expect("symlink");
        }

        #[test]
        fn ext4_3p_ro_harvest_and_seed_hardlinks_3p_only() {
            let scratch = ScratchDir::new("ext4-ro");
            let root = scratch.0.join("ws-root");
            let cas = Arc::new(CasMerkleStore::open(scratch.0.join("cas")).expect("cas"));
            let locks_dir = root.join(D6_META_DIR).join("locks");
            let tree = cas
                .put_tree_cached(&Tree::from_entries(vec![]).expect("t"))
                .expect("put");
            let ws1 = scratch.0.join("ws1");
            write_sample_repo(&ws1, "rev1");
            populate_fake_target(&ws1);
            fs::create_dir_all(&root).expect("mkdir root");
            if reflink_supported(&root) {
                return;
            }

            assert!(harvest_warm_target(&root, &locks_dir, &ws1, &tree, || true));
            assert!(!ws1.join("target").exists());
            let (s1, s2) = (scratch.0.join("s1"), scratch.0.join("s2"));
            write_sample_repo(&s1, "rev1");
            write_sample_repo(&s2, "rev1");
            assert_eq!(
                seed_warm_target_checked(&root, &locks_dir, &cas, &s1, &tree),
                Ok(true)
            );
            assert_eq!(
                seed_warm_target_checked(&root, &locks_dir, &cas, &s2, &tree),
                Ok(true)
            );

            let m1 = fs::metadata(s1.join("target/debug/deps/libserde-0123456789abcdef.rlib"))
                .expect("d1");
            let m2 = fs::metadata(s2.join("target/debug/deps/libserde-0123456789abcdef.rlib"))
                .expect("d2");
            assert_eq!((m1.ino(), m1.permissions().mode() & 0o222), (m2.ino(), 0));
            let d1 =
                fs::metadata(s1.join("target/debug/deps/serde-0123456789abcdef.d")).expect("sd1");
            let d2 =
                fs::metadata(s2.join("target/debug/deps/serde-0123456789abcdef.d")).expect("sd2");
            assert_eq!((d1.ino(), d1.permissions().mode() & 0o222), (d2.ino(), 0));
            assert_eq!(
                fs::metadata(s1.join("target/debug/build/serde-0123456789abcdef/out/gen.rs"))
                    .expect("b1")
                    .ino(),
                fs::metadata(s2.join("target/debug/build/serde-0123456789abcdef/out/gen.rs"))
                    .expect("b2")
                    .ino()
            );
            let f1 = fs::metadata(
                s1.join("target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp"),
            )
            .expect("f1");
            let f2 = fs::metadata(
                s2.join("target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp"),
            )
            .expect("f2");
            assert_ne!(f1.ino(), f2.ino());
            assert_ne!(f1.permissions().mode() & 0o200, 0);
            for gone in [
                "target/debug/app-one",
                "target/debug/incremental",
                "target/debug/deps/libapp_one-fedcba9876543210.rlib",
                "target/debug/deps/integ_test-1111222233334444",
                "target/debug/deps/rel_integ-aabbccdd11223344",
                "target/debug/deps/rel_integ-aabbccdd11223344.d",
                "target/debug/deps/libcustom_path-9999aaaabbbbcccc.rlib",
                "target/debug/deps/evil-symlink",
                "target/debug/build/app-one-fedcba9876543210",
                "target/debug/.fingerprint/app-one-fedcba9876543210",
                "target/debug/.fingerprint/custom_path-9999aaaabbbbcccc",
            ] {
                assert!(!s1.join(gone).exists(), "{gone} must be pruned");
            }
        }

        #[test]
        fn non_cow_refuses_cow_full_without_copy_and_prunes_old_keys() {
            let scratch = ScratchDir::new("failclosed");
            let root = scratch.0.join("ws-root");
            let cas = Arc::new(CasMerkleStore::open(scratch.0.join("cas")).expect("cas"));
            let locks_dir = root.join(D6_META_DIR).join("locks");
            let tree = Digest::parse(&format!("sha256:{}", "1".repeat(64))).expect("digest");
            fs::create_dir_all(&root).expect("mkdir root");
            if !reflink_supported(&root) {
                let ws = scratch.0.join("staged");
                write_sample_repo(&ws, "r-cow");
                let key = workspace_cache_key(&ws).expect("key");
                let cdir = root.join(D6_META_DIR).join(TARGET_CACHE_SUBDIR).join(&key);
                fs::create_dir_all(cdir.join("target/debug/deps")).expect("mkdir");
                fs::write(cdir.join(MODE_FILE), format!("{MODE_COW_FULL}\n")).expect("mode");
                fs::write(cdir.join(BASE_TREE_FILE), format!("{tree}\n")).expect("base");
                fs::write(cdir.join("target/debug/deps/x.rlib"), b"bytes").expect("x");
                assert_eq!(
                    seed_warm_target_checked(&root, &locks_dir, &cas, &ws, &tree),
                    Err("cow_unsupported")
                );
                assert!(!ws.join("target").exists());
            }
            let prune_root = scratch.0.join("prune-root");
            let cache_root = prune_root.join(D6_META_DIR).join(TARGET_CACHE_SUBDIR);
            let p_locks = prune_root.join(D6_META_DIR).join("locks");
            for (idx, sec) in [(1_u64, 101_u64), (2, 202), (3, 303)] {
                let d = cache_root.join(format!("{idx:064x}"));
                fs::create_dir_all(&d).expect("mkdir");
                let t = SystemTime::UNIX_EPOCH + Duration::from_secs(sec);
                fs::File::open(&d)
                    .expect("open")
                    .set_times(fs::FileTimes::new().set_modified(t))
                    .expect("mtime");
            }
            let newest = format!("{:064x}", 3);
            prune_old_target_caches(&cache_root, &p_locks, &newest);
            assert!(!cache_root.join(format!("{:064x}", 1)).exists());
            assert!(cache_root.join(format!("{:064x}", 2)).exists());
            assert!(cache_root.join(newest).exists());
        }

        #[test]
        fn touch_changed_paths_updates_modified_only_and_build_output_stays_out_of_cas() {
            let scratch = ScratchDir::new("diff-touch");
            let cas = Arc::new(CasMerkleStore::open(scratch.0.join("cas")).expect("cas"));
            let d6 = D6Workspace::new(
                "proj",
                scratch.0.join("work"),
                cas.clone(),
                Arc::new(InMemoryRefLedger::new()),
                64 << 20,
            );
            let (a0, b0, b1) = (
                cas.put_bytes_blob(b"a0\n").expect("b").0,
                cas.put_bytes_blob(b"b0\n").expect("b").0,
                cas.put_bytes_blob(b"b1\n").expect("b").0,
            );
            let t0 = cas
                .put_tree_cached(
                    &Tree::from_entries(vec![
                        TreeEntry::file(b"a.txt".to_vec(), &a0, 3),
                        TreeEntry::file(b"b.txt".to_vec(), &b0, 3),
                    ])
                    .expect("t"),
                )
                .expect("p");
            let t1 = cas
                .put_tree_cached(
                    &Tree::from_entries(vec![
                        TreeEntry::file(b"a.txt".to_vec(), &a0, 3),
                        TreeEntry::file(b"b.txt".to_vec(), &b1, 3),
                    ])
                    .expect("t"),
                )
                .expect("p");
            let staged = scratch.0.join("staged");
            fs::create_dir_all(&staged).expect("mkdir");
            let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_001);
            for (n, v) in [("a.txt", b"a0\n"), ("b.txt", b"b1\n")] {
                let p = staged.join(n);
                fs::write(&p, v).expect("w");
                fs::OpenOptions::new()
                    .write(true)
                    .open(&p)
                    .expect("o")
                    .set_times(fs::FileTimes::new().set_modified(old))
                    .expect("t");
            }
            fs::set_permissions(staged.join("b.txt"), fs::Permissions::from_mode(0o444))
                .expect("ro b");
            assert!(touch_changed_paths(&cas, &staged, &t0, &t1));
            assert_eq!(
                fs::metadata(staged.join("a.txt"))
                    .expect("m")
                    .modified()
                    .expect("t"),
                old
            );
            assert!(
                fs::metadata(staged.join("b.txt"))
                    .expect("m")
                    .modified()
                    .expect("t")
                    > old
            );

            let snap = cas
                .cas()
                .put_merkle_snapshot(&Snapshot {
                    tree: t0,
                    parents: vec![],
                    commit_body: format_commit_body(
                        "s <s@l> 1700000000 +0000",
                        "s <s@l> 1700000000 +0000",
                        "init",
                    ),
                })
                .expect("s");
            d6.land_main_snapshot(None, &snap, None, "seed")
                .expect("land");
            let br = BranchName::new("w1").expect("br");
            d6.ensure_branch(&br, None).expect("ensure");
            let ws = d6.mount(&br).expect("mount");
            fs::create_dir_all(Path::new(ws.path()).join("target/debug")).expect("t");
            fs::write(Path::new(ws.path()).join("target/debug/bin"), b"ignored").expect("b");
            assert!(matches!(
                d6.commit(&ws, "noop").expect("commit"),
                Commit::Unchanged
            ));
        }
    }
}
