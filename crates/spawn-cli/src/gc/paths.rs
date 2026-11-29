//! Path primitives every host sweep shares: a child named by one plain
//! component, under a parent whose canonical path is checked again; one
//! tree walk, sizes and ages read without following a symlink; removal of a
//! verified entry. A symlink is never followed and never removed through.

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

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

/// Every entry under `dir`, depth first, no symlink followed: `visit` gets
/// each entry's path and own metadata and says whether to enter it, when it
/// is a directory. An entry that vanishes or cannot be read is passed over.
pub(super) fn walk_no_follow(dir: &Path, visit: &mut dyn FnMut(&Path, &fs::Metadata) -> bool) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if visit(&path, &meta) && meta.is_dir() {
                pending.push(path);
            }
        }
    }
}

pub(super) fn tree_bytes_no_follow(path: &Path, meta: &fs::Metadata) -> u64 {
    if meta.file_type().is_symlink() {
        return 0;
    }
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0_u64;
    walk_no_follow(path, &mut |_, entry| {
        if !entry.is_dir() && !entry.file_type().is_symlink() {
            total = total.saturating_add(entry.len());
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
