//! Descriptor-safe file cloning (`clone_or_copy`, `reflink_file`, `reflink_supported`)
//! and warm `target/` cache (`target_cache`) used by [`crate::D6Workspace`].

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

fn lock_unsupported() -> std::sync::MutexGuard<'static, HashSet<(u64, u64)>> {
    UNSUPPORTED_CLONE_DEVS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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

fn mark_pair_unsupported(from: &fs::File, directory: &impl AsFd) {
    if let Some(pair) = clone_dev_pair(from, directory) {
        let mut set = lock_unsupported();
        if set.len() >= 1024 {
            set.clear();
        }
        set.insert(pair);
        HAS_UNSUPPORTED_DEVS.store(true, Ordering::Relaxed);
    }
}

fn unsupported(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, what.to_string())
}

fn clone_unsupported(errno: Errno) -> bool {
    #[cfg(target_os = "linux")]
    let list = [
        Errno::OPNOTSUPP,
        Errno::NOTTY,
        Errno::XDEV,
        Errno::INVAL,
        Errno::NOSYS,
        Errno::PERM,
    ];
    #[cfg(not(target_os = "linux"))]
    let list = [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::XDEV, Errno::NOSYS];
    list.contains(&errno)
}

fn copy_from_start(from: &fs::File, to: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    #[cfg(target_os = "linux")]
    {
        let (mut in_off, mut out_off) = (0_u64, 0_u64);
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
                Err(err) => return Err(err.into()),
            }
        }
    }
    thread_local! {
        static COPY_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0_u8; 256 * 1024]);
    }
    COPY_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let mut at = 0_u64;
        loop {
            let n = from.read_at(&mut buf, at)?;
            if n == 0 {
                return Ok(());
            }
            to.write_all_at(&buf[..n], at)?;
            at += u64::try_from(n).unwrap_or(0);
        }
    })
}

fn finish_target_mtime(
    to: fs::File,
    src_mtime: Option<std::time::SystemTime>,
    directory: &impl AsFd,
    name: &OsStr,
    kind: CloneKind,
) -> io::Result<(fs::File, CloneKind)> {
    if let Some(mtime) = src_mtime
        && let Err(err) = to.set_times(fs::FileTimes::new().set_modified(mtime))
    {
        drop(to);
        let _ = rustix::fs::unlinkat(directory, name, rustix::fs::AtFlags::empty());
        return Err(err);
    }
    Ok((to, kind))
}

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
        && clone_dev_pair(from, directory).is_some_and(|p| lock_unsupported().contains(&p));

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if !skip_clone {
            match rustix::fs::fclonefileat(from, directory, name, rustix::fs::CloneFlags::NOFOLLOW)
            {
                Ok(()) => {
                    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                    return match rustix::fs::openat(directory, name, flags, Mode::empty()) {
                        Ok(f) => Ok((fs::File::from(f), CloneKind::Reflinked)),
                        Err(e) => {
                            let _ = remove();
                            Err(e.into())
                        }
                    };
                }
                Err(e) if clone_unsupported(e) => mark_pair_unsupported(from, directory),
                Err(e) => return Err(e.into()),
            }
        }
        if !copy {
            return Err(unsupported("fclonefileat: the volume cannot clone"));
        }
    }
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let to = fs::File::from(rustix::fs::openat(directory, name, flags, FILE_MODE)?);
    #[cfg(target_os = "linux")]
    if !skip_clone {
        match rustix::fs::ioctl_ficlone(&to, from) {
            Ok(()) => {
                return finish_target_mtime(to, src_mtime, directory, name, CloneKind::Reflinked);
            }
            Err(e) if clone_unsupported(e) && copy => mark_pair_unsupported(from, directory),
            Err(e) => {
                if clone_unsupported(e) {
                    mark_pair_unsupported(from, directory);
                }
                drop(to);
                let _ = remove();
                return Err(if clone_unsupported(e) {
                    unsupported(format!("FICLONE: {e}"))
                } else {
                    e.into()
                });
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
    {
        let _ = skip_clone;
        if !copy {
            drop(to);
            let _ = remove();
            return Err(unsupported("no copy-on-write clone on this OS"));
        }
    }
    if let Err(err) = copy_from_start(from, &to) {
        drop(to);
        let _ = remove();
        return Err(err);
    }
    finish_target_mtime(to, src_mtime, directory, name, CloneKind::Copied)
}

fn open_pair<'t>(source: &Path, target: &'t Path) -> io::Result<(fs::File, OwnedFd, &'t OsStr)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let from = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::other(format!("{} names no file", target.display())))?;
    let dir = rustix::fs::open(
        parent,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok((from, dir, name))
}

/// Clone `source` into the new file `target` (which must not exist) sharing extents.
pub fn reflink_file(source: &Path, target: &Path) -> io::Result<()> {
    let (from, dir, name) = open_pair(source, target)?;
    clone_at(&from, &dir, name, false).map(drop)
}

/// [`reflink_file`], or a copy (into an exclusively made target) when cloning is unsupported.
pub fn clone_or_copy(source: &Path, target: &Path) -> io::Result<CloneKind> {
    let (from, dir, name) = open_pair(source, target)?;
    clone_at(&from, &dir, name, true).map(|(_, kind)| kind)
}

pub(crate) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Whether files in `directory` can be cloned copy-on-write (16 KiB probe).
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

/// Zero-config warm `target/` cache (`cow-full` / `ext4-3p-ro`).
pub(crate) mod target_cache {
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
            || !has_dir_nofollow(&ws_target.join("debug/deps"))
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
        let cache_dir = cache_root.join(&key);
        if cr_meta.file_type().is_symlink() || fs::symlink_metadata(&cache_dir).is_ok() {
            return false;
        }
        let Some(_lock) = try_lock_key(locks_dir, &key, true) else {
            return false;
        };
        if fs::symlink_metadata(&cache_dir).is_ok() {
            return false;
        }
        let cross_dev = cr_meta.dev() != target_meta.dev();
        let cow = !cross_dev && reflink_supported(root);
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
        if fs::create_dir(&stage_dir).is_err() || !set_mode(&stage_dir, 0o755) {
            remove_tree_forced(&stage_dir);
            return false;
        }
        let staged = if cross_dev {
            copy_target_3p_ro_subset(&ws_target, &staged_target)
        } else {
            fs::rename(&ws_target, &staged_target).is_ok()
        };
        if !staged {
            remove_tree_forced(&stage_dir);
            return false;
        }
        let ok = if cow {
            remove_tree_forced(&staged_target.join("debug/incremental"));
            let _ = fs::remove_file(staged_target.join("debug/.cargo-lock"));
            sanitize_tree_modes(&staged_target, FilePermPolicy::Keep)
                && fs::write(stage_dir.join(MODE_FILE), format!("{MODE_COW_FULL}\n")).is_ok()
                && fs::write(stage_dir.join(BASE_TREE_FILE), format!("{head_tree}\n")).is_ok()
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

    pub(crate) fn seed_warm_target(
        root: &Path,
        locks_dir: &Path,
        store: &CasMerkleStore,
        staged: &Path,
        head_tree: &Digest,
    ) -> bool {
        seed_warm_target_checked(root, locks_dir, store, staged, head_tree).is_ok_and(|s| s)
    }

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
        if c_meta.file_type().is_symlink() || !c_meta.is_dir() {
            return Err("invalid_cache_dir");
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
        let same_dev = c_meta.dev() == s_meta.dev();
        let res = match mode.as_str() {
            MODE_COW_FULL => {
                if same_dev && reflink_supported(staged) {
                    if let Some(base) =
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
                } else {
                    let ws_pkgs = discover_workspace_packages(staged);
                    if seed_ext4_3p_ro(&cached_target, &staged_target, same_dev, Some(&ws_pkgs))
                    {
                        Ok(true)
                    } else {
                        Err("cow_unsupported")
                    }
                }
            }
            MODE_EXT4_3P_RO => {
                if seed_ext4_3p_ro(&cached_target, &staged_target, same_dev, None) {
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

    fn copy_target_3p_ro_subset(ws_target: &Path, staged_target: &Path) -> bool {
        let src_debug = ws_target.join("debug");
        let (src_deps, src_fp, src_build) = (
            src_debug.join("deps"),
            src_debug.join(".fingerprint"),
            src_debug.join("build"),
        );
        if !has_dir_nofollow(&src_deps) || !has_dir_nofollow(&src_fp) {
            return false;
        }
        let dst_debug = staged_target.join("debug");
        if fs::create_dir(staged_target).is_err()
            || !set_mode(staged_target, 0o755)
            || fs::create_dir(&dst_debug).is_err()
            || !set_mode(&dst_debug, 0o755)
        {
            return false;
        }
        for marker in [".rustc_info.json", "CACHEDIR.TAG"] {
            let (src, dst) = (ws_target.join(marker), staged_target.join(marker));
            if fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_file())
                && (clone_or_copy(&src, &dst).is_err() || !set_mode(&dst, 0o644))
            {
                return false;
            }
        }
        copy_target_tree(&src_deps, &dst_debug.join("deps"))
            && copy_target_tree(&src_fp, &dst_debug.join(".fingerprint"))
            && (!has_dir_nofollow(&src_build)
                || copy_target_tree(&src_build, &dst_debug.join("build")))
    }

    fn copy_target_tree(src_dir: &Path, dst_dir: &Path) -> bool {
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
                if !copy_target_tree(&src, &dst) {
                    return false;
                }
            } else if meta.file_type().is_file()
                && (clone_or_copy(&src, &dst).is_err()
                    || !set_mode(&dst, meta.permissions().mode() & 0o777))
            {
                return false;
            }
        }
        true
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
        let (fp_dir, deps_dir, build_dir) = (
            debug_dir.join(".fingerprint"),
            debug_dir.join("deps"),
            debug_dir.join("build"),
        );
        has_dir_nofollow(&deps_dir)
            && collect_depinfo_ws_hashes(&deps_dir, &ws_depinfo_prefixes(ws), &mut ws_hashes)
            && prune_fingerprints(&fp_dir, ws_pkgs, &mut ws_hashes)
            && prune_and_freeze_deps(&deps_dir, &ws_hashes)
            && prune_and_freeze_build(&build_dir, ws_pkgs, &ws_hashes)
            && fs::write(stage_dir.join(MODE_FILE), format!("{MODE_EXT4_3P_RO}\n")).is_ok()
    }

    fn seed_ext4_3p_ro(
        cached_target: &Path,
        staged_target: &Path,
        same_dev: bool,
        ws_pkgs: Option<&HashSet<String>>,
    ) -> bool {
        let (c_debug, s_debug) = (cached_target.join("debug"), staged_target.join("debug"));
        let (c_deps, c_fp, c_build) = (
            c_debug.join("deps"),
            c_debug.join(".fingerprint"),
            c_debug.join("build"),
        );
        if !has_dir_nofollow(&c_deps)
            || !has_dir_nofollow(&c_fp)
            || fs::create_dir(staged_target).is_err()
            || !set_mode(staged_target, 0o755)
            || fs::create_dir(&s_debug).is_err()
            || !set_mode(&s_debug, 0o755)
        {
            return false;
        }
        let mut ws_hashes = HashSet::new();
        if let Some(pkgs) = ws_pkgs {
            let Ok(entries) = fs::read_dir(&c_fp) else {
                return false;
            };
            for entry in entries.flatten() {
                if let Some((pkg, hash)) =
                    split_pkg_hash(&entry.file_name().to_string_lossy())
                    && is_workspace_pkg(pkgs, pkg)
                {
                    ws_hashes.insert(hash.to_string());
                }
            }
            if !collect_depinfo_ws_hashes(&c_deps, &[], &mut ws_hashes) {
                return false;
            }
        }
        let keep_pkg = |name: &str| match ws_pkgs {
            None => true,
            Some(pkgs) => split_pkg_hash(name).is_some_and(|(pkg, hash)| {
                !is_workspace_pkg(pkgs, pkg) && !ws_hashes.contains(hash)
            }),
        };
        let keep_dep = |name: &str| match ws_pkgs {
            None => true,
            Some(pkgs) => dep_filename_hash(name).is_some_and(|(pkg, hash)| {
                !is_workspace_pkg(pkgs, pkg) && !ws_hashes.contains(hash)
            }),
        };
        for marker in [".rustc_info.json", "CACHEDIR.TAG"] {
            let (src, dst) = (cached_target.join(marker), staged_target.join(marker));
            if fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_file())
                && (clone_or_copy(&src, &dst).is_err() || !set_mode(&dst, 0o644))
            {
                return false;
            }
        }
        let fp_op = |src: &Path, dst: &Path, m: &fs::Metadata| {
            clone_or_copy(src, dst).is_ok()
                && set_mode(dst, (m.permissions().mode() & 0o777) | 0o200)
        };
        let ro_op = |src: &Path, dst: &Path, m: &fs::Metadata| {
            let src_mode = m.permissions().mode();
            let frozen = if src_mode & 0o111 != 0 {
                0o555
            } else {
                0o444
            };
            if same_dev && (src_mode & 0o222) == 0 && fs::hard_link(src, dst).is_ok() {
                return true;
            }
            clone_or_copy(src, dst).is_ok() && set_mode(dst, frozen)
        };
        copy_tree_filtered(&c_fp, &s_debug.join(".fingerprint"), &keep_pkg, &fp_op)
            && copy_tree_filtered(&c_deps, &s_debug.join("deps"), &keep_dep, &ro_op)
            && (!has_dir_nofollow(&c_build)
                || copy_tree_filtered(&c_build, &s_debug.join("build"), &keep_pkg, &ro_op))
    }

    fn copy_tree_filtered(
        src_dir: &Path,
        dst_dir: &Path,
        keep_top: &impl Fn(&str) -> bool,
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
            if !keep_top(&entry.file_name().to_string_lossy()) {
                if meta.file_type().is_symlink() {
                    return false;
                }
                continue;
            }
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
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
                continue;
            }
            let open = |write| {
                fs::OpenOptions::new()
                    .write(write)
                    .read(!write)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&path)
            };
            let Ok(file) = open(true).or_else(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    open(false)
                } else {
                    Err(e)
                }
            }) else {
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
            if !keep.contains(&entry.file_name().to_string_lossy().as_ref()) {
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
            if !has_dir_nofollow(&path) {
                remove_tree_forced(&path);
                continue;
            }
            match split_pkg_hash(&entry.file_name().to_string_lossy()) {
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
        let touches = |tok: &str| {
            !tok.is_empty()
                && (!tok.starts_with('/')
                    || prefixes
                        .iter()
                        .any(|p| tok.starts_with(p) && !tok.starts_with(&format!("{p}target/"))))
        };
        text.lines().map(str::trim).any(|line| {
            if line.is_empty() || line.starts_with('#') {
                return false;
            }
            if let Some((_, rhs)) = line.split_once(": ") {
                rhs.split_whitespace().any(touches)
            } else {
                line.strip_suffix(':').is_some_and(|t| touches(t.trim()))
            }
        })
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
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file())
                || path.extension().and_then(|e| e.to_str()) != Some("d")
            {
                continue;
            }
            if let Some(bytes) = read_regular_bytes(&path, MAX_DEPINFO_BYTES)
                && depinfo_touches_workspace(&String::from_utf8_lossy(&bytes), prefixes)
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
            let keep = dep_filename_hash(&entry.file_name().to_string_lossy())
                .is_some_and(|(_, hash)| !ws_hashes.contains(hash));
            if !keep {
                let _ = fs::remove_file(&path);
            } else if !set_mode(
                &path,
                if meta.permissions().mode() & 0o111 != 0 {
                    0o555
                } else {
                    0o444
                },
            ) {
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
            let keep = has_dir_nofollow(&path)
                && split_pkg_hash(&entry.file_name().to_string_lossy()).is_some_and(|(pkg, h)| {
                    !is_workspace_pkg(ws_pkgs, pkg) && !ws_hashes.contains(h)
                });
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
        let insert_pkg = |dir: &Path, pkgs: &mut HashSet<String>| {
            if let Some(t) = read_regular_trimmed(&dir.join("Cargo.toml"), MAX_MANIFEST_BYTES)
                && let Some(name) = parse_package_name(&t)
            {
                pkgs.insert(name);
            }
        };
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
                if let Some(parent) = resolve_safe_rel_dir(ws, prefix)
                    && let Ok(entries) = fs::read_dir(parent)
                {
                    for sub in entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| has_dir_nofollow(p))
                    {
                        insert_pkg(&sub, &mut pkgs);
                    }
                }
            } else if let Some(dir) = resolve_safe_rel_dir(ws, &member)
                && has_dir_nofollow(&dir)
            {
                insert_pkg(&dir, &mut pkgs);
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
            if matches!(seg, "" | "." | ".." | ".git") {
                return None;
            }
            out.push(seg);
            if fs::symlink_metadata(&out).is_ok_and(|m| m.file_type().is_symlink()) {
                return None;
            }
        }
        Some(out)
    }

    fn parse_package_name(toml: &str) -> Option<String> {
        let mut section = "";
        for raw in toml.lines() {
            let line = strip_toml_comment(raw).trim();
            if let Some(hdr) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = hdr.trim();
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
        let (mut section, mut in_members, mut buf) = ("", false, String::new());
        for raw in toml.lines() {
            let line = strip_toml_comment(raw).trim();
            if !in_members
                && let Some(hdr) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            {
                section = hdr.trim();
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

    fn extract_quoted_strings(mut rest: &str) -> Vec<String> {
        let mut out = Vec::new();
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
            && hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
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
        let mut live = Vec::new();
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
            if has_dir_nofollow(&d) {
                let _ = set_mode(&d, 0o700);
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
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicU64, Ordering};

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
                Self(fs::canonicalize(&dir).expect("canonical"))
            }
        }
        impl Drop for ScratchDir {
            fn drop(&mut self) {
                remove_tree_forced(&self.0);
            }
        }

        fn write_sample_repo(dir: &Path) {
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
            fs::write(dir.join("Cargo.lock"), "version = 4\n").expect("lock");
        }

        fn populate_fake_target(ws: &Path, target: &Path) {
            let d = target.join("debug");
            for sub in [
                "deps",
                "build/serde-0123456789abcdef/out",
                "build/app-one-fedcba9876543210",
                ".fingerprint/serde-0123456789abcdef",
                ".fingerprint/app-one-fedcba9876543210",
                "incremental/inc1",
            ] {
                fs::create_dir_all(d.join(sub)).expect("mkdir");
            }
            fs::write(target.join(".rustc_info.json"), "{}").expect("info");
            fs::write(target.join("CACHEDIR.TAG"), "tag").expect("tag");
            fs::write(d.join("app-one"), b"bin").expect("bin");
            fs::write(d.join("deps/libserde-0123456789abcdef.rlib"), b"serde").expect("3p");
            fs::write(
                d.join("deps/serde-0123456789abcdef.d"),
                "/cargo/registry/src/serde/src/lib.rs:\n",
            )
            .expect("3p d");
            let helper = d.join("deps/build-helper-1111222233334444");
            fs::write(&helper, b"#!/bin/sh\n").expect("exec");
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).expect("chmod");
            fs::write(d.join("deps/libapp_one-fedcba9876543210.rlib"), b"app").expect("ws rlib");
            fs::write(
                d.join("deps/custom_path-9999aaaabbbbcccc.rlib"),
                b"pathdep",
            )
            .expect("path rlib");
            fs::write(
                d.join("deps/custom_path-9999aaaabbbbcccc.d"),
                format!("{}/crates/app-one/src/lib.rs:\n", ws.display()),
            )
            .expect("path d");
            fs::write(d.join("build/serde-0123456789abcdef/out/gen.rs"), b"// gen")
                .expect("3p build");
            fs::write(d.join("build/app-one-fedcba9876543210/out"), b"ws-build")
                .expect("ws build");
            fs::write(
                d.join(".fingerprint/serde-0123456789abcdef/invoked.timestamp"),
                b"ts",
            )
            .expect("3p fp");
            fs::write(d.join(".fingerprint/app-one-fedcba9876543210/lib"), b"ws").expect("ws fp");
            symlink("/etc/passwd", d.join("deps/evil-symlink")).expect("symlink");
        }

        fn assert_seeded_modes_and_pruned(staged_target: &Path) {
            let serde = staged_target.join("debug/deps/libserde-0123456789abcdef.rlib");
            assert_eq!(fs::read(&serde).expect("read serde"), b"serde");
            assert_eq!(
                fs::symlink_metadata(&serde)
                    .expect("serde meta")
                    .permissions()
                    .mode()
                    & 0o777,
                0o444
            );
            let helper = staged_target.join("debug/deps/build-helper-1111222233334444");
            assert_eq!(
                fs::symlink_metadata(&helper)
                    .expect("helper meta")
                    .permissions()
                    .mode()
                    & 0o777,
                0o555
            );
            let gen_rs = staged_target.join("debug/build/serde-0123456789abcdef/out/gen.rs");
            assert_eq!(fs::read(&gen_rs).expect("gen"), b"// gen");
            assert_eq!(
                fs::symlink_metadata(&gen_rs)
                    .expect("gen meta")
                    .permissions()
                    .mode()
                    & 0o777,
                0o444
            );
            let fp = staged_target.join(
                "debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp",
            );
            assert_eq!(fs::read(&fp).expect("fp"), b"ts");
            assert_ne!(
                fs::symlink_metadata(&fp)
                    .expect("fp meta")
                    .permissions()
                    .mode()
                    & 0o200,
                0
            );
            assert_eq!(
                fs::read(staged_target.join(".rustc_info.json")).expect("marker"),
                b"{}"
            );
            for gone in [
                "debug/app-one",
                "debug/incremental",
                "debug/deps/libapp_one-fedcba9876543210.rlib",
                "debug/deps/custom_path-9999aaaabbbbcccc.rlib",
                "debug/deps/custom_path-9999aaaabbbbcccc.d",
                "debug/deps/evil-symlink",
                "debug/build/app-one-fedcba9876543210",
                "debug/.fingerprint/app-one-fedcba9876543210",
            ] {
                assert!(!staged_target.join(gone).exists(), "{gone} must be pruned");
            }
        }

        #[test]
        fn cross_dev_seed_copy_fallback_preserves_modes_and_strips_workspace() {
            let scratch = ScratchDir::new("seed-copy");
            let ws = scratch.0.join("ws");
            write_sample_repo(&ws);
            let cache = scratch.0.join("cache");
            let cached_target = cache.join("target");
            populate_fake_target(&ws, &cached_target);
            let ws_pkgs = discover_workspace_packages(&ws);
            assert!(ws_pkgs.contains("app-one"));
            assert!(prepare_ext4_3p_ro(&cache, &cached_target, &ws, &ws_pkgs));

            let staged = scratch.0.join("staged");
            write_sample_repo(&staged);
            assert!(seed_ext4_3p_ro(
                &cached_target,
                &staged.join("target"),
                false,
                None
            ));
            assert_seeded_modes_and_pruned(&staged.join("target"));
            let copied = fs::symlink_metadata(
                staged.join("target/debug/deps/libserde-0123456789abcdef.rlib"),
            )
            .expect("copied meta");
            let cached = fs::symlink_metadata(
                cached_target.join("debug/deps/libserde-0123456789abcdef.rlib"),
            )
            .expect("cached meta");
            assert_ne!(copied.ino(), cached.ino());
            assert_eq!(copied.nlink(), 1);

            let same_dev_staged = scratch.0.join("same-dev");
            write_sample_repo(&same_dev_staged);
            assert!(seed_ext4_3p_ro(
                &cached_target,
                &same_dev_staged.join("target"),
                true,
                None
            ));
            let linked = fs::symlink_metadata(
                same_dev_staged.join("target/debug/deps/libserde-0123456789abcdef.rlib"),
            )
            .expect("linked meta");
            assert_eq!(linked.ino(), cached.ino());
            assert!(linked.nlink() >= 2);
            let fp_cached = fs::symlink_metadata(cached_target.join(
                "debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp",
            ))
            .expect("fp cached");
            let fp_staged = fs::symlink_metadata(same_dev_staged.join(
                "target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp",
            ))
            .expect("fp staged");
            assert_ne!(fp_staged.ino(), fp_cached.ino());
            assert_ne!(fp_staged.permissions().mode() & 0o200, 0);
        }

        #[test]
        fn cross_dev_harvest_copies_3p_subset_then_strips_and_freezes() {
            let scratch = ScratchDir::new("harvest-copy");
            let ws = scratch.0.join("ws");
            write_sample_repo(&ws);
            populate_fake_target(&ws, &ws.join("target"));
            let cache = scratch.0.join("cache");
            fs::create_dir_all(&cache).expect("mkdir cache");
            let staged_target = cache.join("target");
            assert!(copy_target_3p_ro_subset(&ws.join("target"), &staged_target));
            assert!(staged_target
                .join("debug/deps/libserde-0123456789abcdef.rlib")
                .exists());
            for skipped in [
                "debug/app-one",
                "debug/incremental",
                "debug/deps/evil-symlink",
            ] {
                assert!(!staged_target.join(skipped).exists(), "{skipped} copied");
            }
            let ws_pkgs = discover_workspace_packages(&ws);
            assert!(prepare_ext4_3p_ro(&cache, &staged_target, &ws, &ws_pkgs));
            assert_eq!(
                fs::read_to_string(cache.join(MODE_FILE)).expect("mode"),
                format!("{MODE_EXT4_3P_RO}\n")
            );
            assert_seeded_modes_and_pruned(&staged_target);
        }
    }
}
