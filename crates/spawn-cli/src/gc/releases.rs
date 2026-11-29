//! Release GC: `releases/`, `web-extracted/` and the legacy `web.prev` /
//! `web.pre-symlink` beyond the retained set, staged under the upgrade lock
//! and removed after it.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::paths::{
    age_exceeds, age_within, canonical_real_dir, remove_verified_entry, tree_bytes_no_follow,
    verified_child_path,
};
use super::report::ReleaseGcOutcome;
use super::retained::{
    TryLockOutcome, collect_symlink_release_tags, is_valid_dir_symlink, read_upgrade_state_tags,
    try_lock_self_upgrade,
};
use super::trash::{StagedTrash, detach_verified_dir, sweep_stale_trash_roots};

const PRE_UPGRADE_RETENTION_SECS: u64 = 14 * 86_400;
const LEGACY_WEB_RETENTION_SECS: u64 = 7 * 86_400;

struct ReleaseSweepCtx<'a> {
    rsi_dir: &'a Path,
    canonical_rsi: &'a Path,
    keep_releases: usize,
    apply: bool,
    now: SystemTime,
}

fn prune_release_dirs(
    ctx: &ReleaseSweepCtx<'_>,
    retained: &mut BTreeSet<String>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let releases_dir = ctx.rsi_dir.join("releases");
    let Some(releases_canon) = canonical_real_dir(ctx.canonical_rsi, &releases_dir, warnings)?
    else {
        return Ok(());
    };
    let mut release_entries: Vec<(String, PathBuf, fs::Metadata, SystemTime)> = Vec::new();
    for entry in fs::read_dir(&releases_dir)
        .map_err(|err| format!("read_dir {}: {err}", releases_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((tag, path, meta)) =
            verified_child_path(&releases_canon, &releases_dir, &entry.file_name())?
        else {
            continue;
        };
        if tag.starts_with('.') {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            warnings.push(format!(
                "skipping non-dir/symlink release entry {}",
                path.display()
            ));
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        release_entries.push((tag, path, meta, mtime));
    }

    release_entries.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
    for (idx, (tag, _, _, mtime)) in release_entries.iter().enumerate() {
        if idx < ctx.keep_releases
            || (tag.starts_with("pre-upgrade-")
                && age_within(
                    ctx.now,
                    *mtime,
                    Duration::from_secs(PRE_UPGRADE_RETENTION_SECS),
                ))
        {
            retained.insert(tag.clone());
        }
    }

    for (tag, path, meta, _) in release_entries {
        if retained.contains(&tag) {
            continue;
        }
        detach_verified_dir(
            &releases_canon,
            &path,
            &meta,
            &tag,
            ctx.apply,
            dry_paths,
            staged,
        )?;
        out.pruned_releases.push(tag);
    }
    Ok(())
}

fn prune_web_extracted(
    ctx: &ReleaseSweepCtx<'_>,
    retained: &BTreeSet<String>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let web_dir = ctx.rsi_dir.join("web-extracted");
    let Some(web_canon) = canonical_real_dir(ctx.canonical_rsi, &web_dir, warnings)? else {
        return Ok(());
    };
    let mut candidates = Vec::new();
    for entry in
        fs::read_dir(&web_dir).map_err(|err| format!("read_dir {}: {err}", web_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((tag, path, meta)) =
            verified_child_path(&web_canon, &web_dir, &entry.file_name())?
        else {
            continue;
        };
        if tag.starts_with('.') {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            warnings.push(format!(
                "skipping non-dir/symlink web-extracted entry {}",
                path.display()
            ));
            continue;
        }
        if !retained.contains(&tag) {
            candidates.push((tag, path, meta));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    for (tag, path, meta) in candidates {
        detach_verified_dir(&web_canon, &path, &meta, &tag, ctx.apply, dry_paths, staged)?;
        out.pruned_web_extracted.push(tag);
    }
    Ok(())
}

fn prune_legacy_web(
    ctx: &ReleaseSweepCtx<'_>,
    out: &mut ReleaseGcOutcome,
    dry_paths: &mut Vec<PathBuf>,
    staged: &mut Vec<StagedTrash>,
) -> Result<(), String> {
    if !is_valid_dir_symlink(&ctx.rsi_dir.join("web"))
        || !is_valid_dir_symlink(&ctx.rsi_dir.join("previous"))
    {
        return Ok(());
    }
    for legacy in ["web.prev", "web.pre-symlink"] {
        let Some((name, path, meta)) =
            verified_child_path(ctx.canonical_rsi, ctx.rsi_dir, OsStr::new(legacy))?
        else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if age_exceeds(
            ctx.now,
            mtime,
            Duration::from_secs(LEGACY_WEB_RETENTION_SECS),
        ) {
            detach_verified_dir(
                ctx.canonical_rsi,
                &path,
                &meta,
                &name,
                ctx.apply,
                dry_paths,
                staged,
            )?;
            out.pruned_legacy_web.push(name);
        }
    }
    Ok(())
}

pub(super) fn sweep_releases(
    rsi_dir: &Path,
    keep_releases: usize,
    apply: bool,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<ReleaseGcOutcome, String> {
    let rsi_meta = match fs::symlink_metadata(rsi_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReleaseGcOutcome {
                skipped_reason: Some("rsi_dir_missing".to_string()),
                ..ReleaseGcOutcome::default()
            });
        }
        Err(err) => return Err(format!("stat {}: {err}", rsi_dir.display())),
    };
    if rsi_meta.file_type().is_symlink() || !rsi_meta.is_dir() {
        return Err(format!(
            "rsi_dir {} must be a real non-symlink directory",
            rsi_dir.display()
        ));
    }
    let canonical_rsi = fs::canonicalize(rsi_dir)
        .map_err(|err| format!("canonicalize {}: {err}", rsi_dir.display()))?;

    let lock_guard = match try_lock_self_upgrade(rsi_dir, apply) {
        Ok(guard) => guard,
        Err(TryLockOutcome::Busy) => {
            return Ok(ReleaseGcOutcome {
                skipped_reason: Some("upgrade_in_progress".to_string()),
                ..ReleaseGcOutcome::default()
            });
        }
        Err(TryLockOutcome::Error(err)) => return Err(err),
    };

    let mut retained = BTreeSet::new();
    collect_symlink_release_tags(rsi_dir, &canonical_rsi, &mut retained);
    if !read_upgrade_state_tags(rsi_dir, &mut retained)? {
        drop(lock_guard);
        warnings.push("corrupt or unreadable upgrade-state.json; skipping release GC".to_string());
        return Ok(ReleaseGcOutcome {
            skipped_reason: Some("corrupt_upgrade_state".to_string()),
            retained_tags: retained.into_iter().collect(),
            ..ReleaseGcOutcome::default()
        });
    }

    let ctx = ReleaseSweepCtx {
        rsi_dir,
        canonical_rsi: &canonical_rsi,
        keep_releases,
        apply,
        now,
    };
    let mut out = ReleaseGcOutcome::default();
    let mut dry_paths = Vec::new();
    let mut staged = Vec::new();
    prune_release_dirs(
        &ctx,
        &mut retained,
        &mut out,
        &mut dry_paths,
        &mut staged,
        warnings,
    )?;
    prune_web_extracted(
        &ctx,
        &retained,
        &mut out,
        &mut dry_paths,
        &mut staged,
        warnings,
    )?;
    prune_legacy_web(&ctx, &mut out, &mut dry_paths, &mut staged)?;

    // Release `self-upgrade.lock` immediately after metadata + O(1) atomic renames;
    // recursive `remove_dir_all` runs outside the upgrade lock below.
    drop(lock_guard);

    for item in staged {
        let meta = match fs::symlink_metadata(&item.trash_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("stat {}: {err}", item.trash_path.display())),
        };
        let bytes = remove_verified_entry(&item.parent_canon, &item.trash_path, &meta, true)?;
        out.freed_bytes = out.freed_bytes.saturating_add(bytes);
    }
    for path in dry_paths {
        if let Ok(meta) = fs::symlink_metadata(&path) {
            out.freed_bytes = out
                .freed_bytes
                .saturating_add(tree_bytes_no_follow(&path, &meta));
        }
    }

    // Reclaim stale leftover `.gc-trash-*` directories (>1h) from any interrupted run.
    sweep_stale_trash_roots(
        &canonical_rsi,
        rsi_dir,
        now,
        apply,
        &mut out.freed_bytes,
        warnings,
    )?;

    out.pruned_releases.sort();
    out.retained_tags = retained.into_iter().collect();
    Ok(out)
}
