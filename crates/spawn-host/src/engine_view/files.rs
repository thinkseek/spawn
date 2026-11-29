//! Making the view's directories and files: 0700 directories, atomic
//! no-clobber seeds, empty mount files, the engine's home and `TMPDIR`.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::layout::TMP_FALLBACK;
use super::paths::canonical_directory;

pub(super) fn ensure_dir_0700(path: &Path, what: &str) -> Result<PathBuf, String> {
    if std::fs::symlink_metadata(path).is_err() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|error| format!("create {what} {}: {error}", path.display()))?;
    }
    canonical_directory(path, what)
}

static ATOMIC_SEED_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn copy_file_atomic_noclobber(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Ok(());
    }
    let bytes = std::fs::read(src).map_err(|error| format!("read {}: {error}", src.display()))?;
    let parent = dst
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", dst.display()))?;
    let (tmp_path, mut tmp_file) = loop {
        let seq = ATOMIC_SEED_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".seed-{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!("create temp seed {}: {error}", candidate.display()));
            }
        }
    };
    let write_res = tmp_file.write_all(&bytes);
    drop(tmp_file);
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write {}: {error}", dst.display()));
    }
    if let Err(error) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("chmod {}: {error}", dst.display()));
    }
    let link_res = std::fs::hard_link(&tmp_path, dst);
    let _ = std::fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("publish {}: {error}", dst.display())),
    }
}

pub(super) fn ensure_empty_mount_file(path: &Path) -> Result<(), String> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("chmod {}: {error}", path.display()))?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("create {}: {error}", path.display())),
    }
}

pub(super) fn write_file_atomic_noclobber(
    dst: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<(), String> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Ok(());
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", dst.display()))?;
    let (tmp_path, mut tmp_file) = loop {
        let seq = ATOMIC_SEED_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".seed-{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!("create temp seed {}: {error}", candidate.display()));
            }
        }
    };
    let write_res = tmp_file.write_all(bytes);
    drop(tmp_file);
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write {}: {error}", dst.display()));
    }
    if let Err(error) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("chmod {}: {error}", dst.display()));
    }
    let link_res = std::fs::hard_link(&tmp_path, dst);
    let _ = std::fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("publish {}: {error}", dst.display())),
    }
}

/// The engine's own `TMPDIR`: [`TMP_FALLBACK`] below its home, made 0700
/// when missing, and still below that home once resolved (a link out of
/// it is refused). Never the loop's shared `TMPDIR`.
pub(super) fn engine_tmpdir(engine_home: &Path) -> Result<PathBuf, String> {
    let dir = engine_home.join(TMP_FALLBACK);
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("create {}: {error}", dir.display())),
    }
    let canonical =
        std::fs::canonicalize(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    if canonical.is_dir() && canonical.starts_with(engine_home) && canonical != engine_home {
        Ok(canonical)
    } else {
        Err(format!(
            "the engine's TMPDIR {} leaves its home {}",
            dir.display(),
            engine_home.display()
        ))
    }
}

/// The engine's home, made 0700 (its missing parents too) when missing,
/// and canonical; refused unless it resolves where it was checked
/// (`prospective`) and is a directory.
pub(super) fn make_engine_home(wanted: &Path, prospective: &Path) -> Result<PathBuf, String> {
    if std::fs::symlink_metadata(wanted).is_err() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(wanted)
            .map_err(|error| format!("create the engine's home {}: {error}", wanted.display()))?;
    }
    let made = canonical_directory(wanted, "the engine's home")?;
    if made == prospective {
        Ok(made)
    } else {
        Err(format!(
            "the engine's home {} resolves to {}, not {} where it was checked",
            wanted.display(),
            made.display(),
            prospective.display()
        ))
    }
}
