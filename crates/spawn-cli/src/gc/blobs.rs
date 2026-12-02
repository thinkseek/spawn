//! The node-artifacts content store: the digests it must keep (active jobs
//! and `registry-manifest.json`), its `.cache/` and `.tmp/` entries and its
//! `sha256/` and `blake3/` blobs, each re-checked just before it goes.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use spawn_postgres::{ActiveRemoteJobRefs, NodeRelease};

use super::paths::{
    age_exceeds, age_within, canonical_real_dir, max_dir_mtime_no_follow, remove_verified_entry,
    verified_child_path,
};
use super::report::ArtifactGcOutcome;

fn collect_digests_from_text(text: &str, out: &mut BTreeSet<String>) {
    for algo in ["sha256:", "blake3:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(algo) {
            let after = &rest[pos + algo.len()..];
            if after.len() >= 64 {
                let hex = &after[..64];
                if hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    out.insert(format!("{algo}{}", hex.to_ascii_lowercase()));
                }
            }
            rest = &rest[pos + algo.len()..];
        }
    }
}

pub(super) fn protect_registry_manifest(
    artifacts_dir: &Path,
    protected: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let manifest_path = artifacts_dir.join("registry-manifest.json");
    let meta = match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(format!("stat {}: {err}", manifest_path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
        return Ok(false);
    }
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return Ok(false);
    };
    collect_digests_from_text(&raw, protected);
    Ok(true)
}

/// Keep every content-addressed blob referenced by the active fleet release
/// ledger row (Issue #350): the staged `spawn-node-linux-*` binaries live at
/// `sha256/<shard>/<hex>` and their asset values are already the exact
/// `sha256:<64hex>` protected-set keys `prune_artifact_blobs` compares.
/// A release that is armed but whose blobs were somehow missing must not be
/// GC'd into a broken offer; the owner republishes to restage.
pub(super) fn protect_node_release(release: &NodeRelease, protected: &mut BTreeSet<String>) {
    for digest in release.asset_digests() {
        protected.insert(digest.to_string());
    }
}

/// R3 P1#2: the dedicated OS advisory lock serializing release publish
/// (CAS reuse/presence check + staging through the ledger commit) against
/// GC blob pruning (protected-digest read from Postgres through unlink).
///
/// The file lives at the artifacts root as `<cas_root>/.release-gc.lock`.
/// The top-level root walk skips every dot-prefixed entry and the blob
/// sweeps only descend into `sha256/`/`blake3/`, so the lock file is never
/// treated as a blob; [`prune_artifact_blobs`] additionally matches the name
/// explicitly for defense in depth. Both production paths acquire this lock
/// BEFORE opening/querying Postgres (file lock -> DB), so the lock order is
/// uniform and no deadlock is possible.
pub(crate) const RELEASE_GC_LOCK_FILE: &str = ".release-gc.lock";

/// A held exclusive `flock` on [`RELEASE_GC_LOCK_FILE`]. The guard covers the
/// whole critical section — publish's CAS check/stage and
/// `spawn_node_set_release` commit, or GC's ledger read and every unlink —
/// and releases the advisory lock on drop (the `File` closes).
pub(crate) struct ReleaseGcLock {
    _file: fs::File,
}

/// Acquire the blocking exclusive release/GC serialization lock under
/// `cas_root`. The lock file is created if absent and opened with `O_NOFOLLOW`
/// so a symlink planted at the lock path cannot redirect the flock.
pub(crate) fn acquire_release_gc_lock(cas_root: &Path) -> Result<ReleaseGcLock, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::create_dir_all(cas_root)
        .map_err(|err| format!("create artifacts root {}: {err}", cas_root.display()))?;
    let lock_path = cas_root.join(RELEASE_GC_LOCK_FILE);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW).bits().cast_signed())
        .open(&lock_path)
        .map_err(|err| format!("open release-gc lock {}: {err}", lock_path.display()))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|err| format!("flock release-gc lock {}: {err}", lock_path.display()))?;
    Ok(ReleaseGcLock { _file: file })
}

pub(super) struct ArtifactSweepCtx<'a> {
    pub(super) retention: Duration,
    pub(super) apply: bool,
    pub(super) refs: &'a ActiveRemoteJobRefs,
    pub(super) now: SystemTime,
}

pub(super) fn confirm_still_expired_before_delete(
    parent_canon: &Path,
    path: &Path,
    retention: Duration,
    dir_mode: bool,
) -> Result<Option<fs::Metadata>, String> {
    let Some(parent) = path.parent() else {
        return Err(format!("path without parent: {}", path.display()));
    };
    let actual_parent = fs::canonicalize(parent)
        .map_err(|err| format!("canonicalize {}: {err}", parent.display()))?;
    if actual_parent != parent_canon {
        return Err(format!("escaped parent boundary for {}", path.display()));
    }
    let fresh_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };
    if fresh_meta.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", path.display()));
    }
    let fresh_mtime = if dir_mode {
        max_dir_mtime_no_follow(path, &fresh_meta)
    } else {
        fresh_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)
    };
    if !age_exceeds(SystemTime::now(), fresh_mtime, retention) {
        return Ok(None);
    }
    Ok(Some(fresh_meta))
}

pub(super) fn sweep_artifacts_cache_and_tmp(
    ctx: &ArtifactSweepCtx<'_>,
    artifacts_canon: &Path,
    artifacts_dir: &Path,
    protected: &mut BTreeSet<String>,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let cache_dir = artifacts_dir.join(".cache");
    if let Some(cache_canon) = canonical_real_dir(artifacts_canon, &cache_dir, warnings)? {
        for entry in fs::read_dir(&cache_dir)
            .map_err(|err| format!("read_dir {}: {err}", cache_dir.display()))?
        {
            let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
            let Some((_, path, meta)) =
                verified_child_path(&cache_canon, &cache_dir, &entry.file_name())?
            else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let mut entry_digests = BTreeSet::new();
            if let Ok(text) = fs::read_to_string(&path) {
                collect_digests_from_text(&text, &mut entry_digests);
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let active_hit = entry_digests
                .iter()
                .any(|d| ctx.refs.artifact_digests.contains(d));
            if active_hit || age_within(ctx.now, mtime, ctx.retention) {
                protected.extend(entry_digests);
                continue;
            }
            let delete_meta = if ctx.apply {
                let Some(fresh_meta) =
                    confirm_still_expired_before_delete(&cache_canon, &path, ctx.retention, false)?
                else {
                    protected.extend(entry_digests);
                    continue;
                };
                fresh_meta
            } else {
                meta
            };
            let bytes = remove_verified_entry(&cache_canon, &path, &delete_meta, ctx.apply)?;
            out.freed_bytes = out.freed_bytes.saturating_add(bytes);
            out.pruned_cache_entries += 1;
        }
    }

    let tmp_dir = artifacts_dir.join(".tmp");
    if let Some(tmp_canon) = canonical_real_dir(artifacts_canon, &tmp_dir, warnings)? {
        for entry in fs::read_dir(&tmp_dir)
            .map_err(|err| format!("read_dir {}: {err}", tmp_dir.display()))?
        {
            let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
            let Some((_, path, meta)) =
                verified_child_path(&tmp_canon, &tmp_dir, &entry.file_name())?
            else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let mtime = max_dir_mtime_no_follow(&path, &meta);
            if age_exceeds(ctx.now, mtime, ctx.retention) {
                let delete_meta = if ctx.apply {
                    let Some(fresh_meta) = confirm_still_expired_before_delete(
                        &tmp_canon,
                        &path,
                        ctx.retention,
                        true,
                    )?
                    else {
                        continue;
                    };
                    fresh_meta
                } else {
                    meta
                };
                let bytes = remove_verified_entry(&tmp_canon, &path, &delete_meta, ctx.apply)?;
                out.freed_bytes = out.freed_bytes.saturating_add(bytes);
                out.pruned_tmp_entries += 1;
            }
        }
    }
    Ok(())
}

pub(super) fn prune_artifact_blobs(
    ctx: &ArtifactSweepCtx<'_>,
    art_canon: &Path,
    artifacts_dir: &Path,
    protected: &BTreeSet<String>,
    // P1#5: the active release ledger re-read by the caller immediately
    // before the sweep. Even if the `protected` snapshot predates a publish
    // that reused an expired CAS blob, the digest is re-checked here at the
    // unlink site; the mtime re-stat in `confirm_still_expired_before_delete`
    // is the second half of the race closure (the reuse path touches mtime).
    release: Option<&NodeRelease>,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    for algo in ["sha256", "blake3"] {
        let algo_dir = artifacts_dir.join(algo);
        let Some(algo_canon) = canonical_real_dir(art_canon, &algo_dir, warnings)? else {
            continue;
        };
        for shard_entry in fs::read_dir(&algo_dir)
            .map_err(|err| format!("read_dir {}: {err}", algo_dir.display()))?
        {
            let shard_entry = shard_entry.map_err(|err| format!("read_dir entry: {err}"))?;
            let Some((shard_name, shard_path, shard_meta)) =
                verified_child_path(&algo_canon, &algo_dir, &shard_entry.file_name())?
            else {
                continue;
            };
            if shard_meta.file_type().is_symlink() || !shard_meta.is_dir() {
                continue;
            }
            let shard_canon = fs::canonicalize(&shard_path)
                .map_err(|err| format!("canonicalize {}: {err}", shard_path.display()))?;
            for blob_entry in fs::read_dir(&shard_path)
                .map_err(|err| format!("read_dir {}: {err}", shard_path.display()))?
            {
                let blob_entry = blob_entry.map_err(|err| format!("read_dir entry: {err}"))?;
                let Some((hex, blob_path, blob_meta)) =
                    verified_child_path(&shard_canon, &shard_path, &blob_entry.file_name())?
                else {
                    continue;
                };
                if blob_meta.file_type().is_symlink() || !blob_meta.is_file() {
                    continue;
                }
                let digest = format!("{algo}:{}", hex.to_ascii_lowercase());
                if protected.contains(&digest) {
                    continue;
                }
                // Unlink-site re-check against the live release ledger handed
                // to this sweep (defense in depth for the publish/GC race).
                if release.is_some_and(|r| r.asset_digests().any(|d| d == digest.as_str())) {
                    continue;
                }
                let mtime = blob_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if age_exceeds(ctx.now, mtime, ctx.retention) {
                    let delete_meta = if ctx.apply {
                        let Some(fresh_meta) = confirm_still_expired_before_delete(
                            &shard_canon,
                            &blob_path,
                            ctx.retention,
                            false,
                        )?
                        else {
                            continue;
                        };
                        fresh_meta
                    } else {
                        blob_meta
                    };
                    let bytes =
                        remove_verified_entry(&shard_canon, &blob_path, &delete_meta, ctx.apply)?;
                    out.freed_bytes = out.freed_bytes.saturating_add(bytes);
                    out.pruned_artifacts
                        .push(format!("{algo}/{shard_name}/{hex}"));
                }
            }
            if ctx.apply && fs::read_dir(&shard_path).is_ok_and(|mut it| it.next().is_none()) {
                let _ = fs::remove_dir(&shard_path);
            }
        }
    }
    Ok(())
}
