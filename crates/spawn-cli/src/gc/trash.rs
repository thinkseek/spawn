//! Staging doomed release trees: each is renamed to a sibling
//! `.gc-trash-<pid>-<seq>-<tag>` under the upgrade lock and removed after
//! it; the rename resets the staged directory's mtime to the staging instant
//! so the one-hour stale grace protects a freshly staged tree even when the
//! release itself was old. A `.gc-trash-*` an interrupted run left goes once
//! it is an hour old.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::paths::{
    age_exceeds, canonical_real_dir, remove_verified_entry, verified_child_path,
    verify_non_symlink_under_parent,
};

pub(super) const GC_TRASH_PREFIX: &str = ".gc-trash-";
const GC_TRASH_STALE_SECS: u64 = 3_600;

static TRASH_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) struct StagedTrash {
    pub(super) parent_canon: PathBuf,
    pub(super) trash_path: PathBuf,
}

pub(super) fn detach_verified_dir(
    parent_canon: &Path,
    child: &Path,
    meta: &fs::Metadata,
    label: &str,
    apply: bool,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
) -> Result<(), String> {
    verify_non_symlink_under_parent(parent_canon, child, meta)?;
    if !meta.is_dir() {
        return Err(format!("expected directory {}", child.display()));
    }
    if !apply {
        dry_paths.push(child.to_path_buf());
        return Ok(());
    }
    let parent = child
        .parent()
        .ok_or_else(|| format!("path without parent: {}", child.display()))?;
    let seq = TRASH_SEQ.fetch_add(1, Ordering::Relaxed);
    let trash_name = format!("{GC_TRASH_PREFIX}{}-{seq}-{label}", std::process::id());
    let trash_path = parent.join(trash_name);
    fs::rename(child, &trash_path).map_err(|err| {
        format!(
            "rename {} -> {}: {err}",
            child.display(),
            trash_path.display()
        )
    })?;
    // The rename preserves the moved release directory's old mtime. The
    // stale-trash sweep judges a `.gc-trash-*` entry by THAT mtime against
    // the 1h grace, so a freshly staged release whose tree is days old
    // would look stale immediately and lose its full interruption grace
    // (#342). Reset the staged directory's mtime to now so the grace runs
    // from the staging instant. The current run removes its own staged
    // entries directly below; this protects leftovers from an interrupted
    // run and any staging path that defers removal.
    let now = SystemTime::now();
    let trash_handle = fs::OpenOptions::new()
        .read(true)
        .open(&trash_path)
        .map_err(|err| {
            format!(
                "open staged trash {} for mtime reset: {err}",
                trash_path.display()
            )
        })?;
    trash_handle.set_modified(now).map_err(|err| {
        format!(
            "reset mtime of staged trash {}: {err}",
            trash_path.display()
        )
    })?;
    staged.push(StagedTrash {
        parent_canon: parent_canon.to_path_buf(),
        trash_path,
    });
    Ok(())
}

fn sweep_stale_trash_in_dir(
    parent_canon: &Path,
    parent_dir: &Path,
    now: SystemTime,
    apply: bool,
    freed_bytes: &mut u64,
) -> Result<(), String> {
    let entries = match fs::read_dir(parent_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("read_dir {}: {err}", parent_dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((name, path, meta)) =
            verified_child_path(parent_canon, parent_dir, &entry.file_name())?
        else {
            continue;
        };
        if !name.starts_with(GC_TRASH_PREFIX) || meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if age_exceeds(now, mtime, Duration::from_secs(GC_TRASH_STALE_SECS)) {
            let bytes = remove_verified_entry(parent_canon, &path, &meta, apply)?;
            *freed_bytes = freed_bytes.saturating_add(bytes);
        }
    }
    Ok(())
}

pub(super) fn sweep_stale_trash_roots(
    canonical_rsi: &Path,
    rsi_dir: &Path,
    now: SystemTime,
    apply: bool,
    freed_bytes: &mut u64,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    if let Some(rel_canon) = canonical_real_dir(canonical_rsi, &rsi_dir.join("releases"), warnings)?
    {
        sweep_stale_trash_in_dir(
            &rel_canon,
            &rsi_dir.join("releases"),
            now,
            apply,
            freed_bytes,
        )?;
    }
    if let Some(web_canon) =
        canonical_real_dir(canonical_rsi, &rsi_dir.join("web-extracted"), warnings)?
    {
        sweep_stale_trash_in_dir(
            &web_canon,
            &rsi_dir.join("web-extracted"),
            now,
            apply,
            freed_bytes,
        )?;
    }
    sweep_stale_trash_in_dir(canonical_rsi, rsi_dir, now, apply, freed_bytes)?;
    Ok(())
}
