//! Orphan `node-results/` and `node-artifacts/` GC: only with the
//! database's active jobs in hand (fail-closed without them).

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use spawn_postgres::{ActiveRemoteJobRefs, NodeRelease};

use super::blobs::{
    ArtifactSweepCtx, RELEASE_GC_LOCK_FILE, protect_node_release, protect_registry_manifest,
    prune_artifact_blobs, sweep_artifacts_cache_and_tmp,
};
use super::paths::{
    age_exceeds, max_dir_mtime_no_follow, remove_verified_entry, verified_child_path,
};
use super::report::ArtifactGcOutcome;

fn job_id_of_result_entry(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((job_id, epoch))
            if !job_id.is_empty()
                && !epoch.is_empty()
                && epoch.bytes().all(|b| b.is_ascii_digit()) =>
        {
            job_id
        }
        _ => name,
    }
}

fn prune_node_results(
    ctx: &ArtifactSweepCtx<'_>,
    results_dir: &Path,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let Ok(res_meta) = fs::symlink_metadata(results_dir) else {
        return Ok(());
    };
    if res_meta.file_type().is_symlink() || !res_meta.is_dir() {
        warnings.push(format!(
            "refusing non-dir/symlink results_dir {}",
            results_dir.display()
        ));
        return Ok(());
    }
    let res_canon = fs::canonicalize(results_dir)
        .map_err(|err| format!("canonicalize {}: {err}", results_dir.display()))?;
    for entry in fs::read_dir(results_dir)
        .map_err(|err| format!("read_dir {}: {err}", results_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((name, path, meta)) =
            verified_child_path(&res_canon, results_dir, &entry.file_name())?
        else {
            continue;
        };
        if name.starts_with('.') || meta.file_type().is_symlink() {
            continue;
        }
        let job_id = job_id_of_result_entry(&name);
        if ctx.refs.job_ids.contains(job_id) {
            continue;
        }
        let mtime = max_dir_mtime_no_follow(&path, &meta);
        if age_exceeds(ctx.now, mtime, ctx.retention) {
            let bytes = remove_verified_entry(&res_canon, &path, &meta, ctx.apply)?;
            out.freed_bytes = out.freed_bytes.saturating_add(bytes);
            out.pruned_results.push(name);
        }
    }
    Ok(())
}

fn prune_node_artifacts(
    ctx: &ArtifactSweepCtx<'_>,
    artifacts_dir: &Path,
    release: Option<&NodeRelease>,
    out: &mut ArtifactGcOutcome,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let Ok(art_meta) = fs::symlink_metadata(artifacts_dir) else {
        return Ok(());
    };
    if art_meta.file_type().is_symlink() || !art_meta.is_dir() {
        warnings.push(format!(
            "refusing non-dir/symlink artifacts_dir {}",
            artifacts_dir.display()
        ));
        return Ok(());
    }
    let art_canon = fs::canonicalize(artifacts_dir)
        .map_err(|err| format!("canonicalize {}: {err}", artifacts_dir.display()))?;
    let mut protected = ctx.refs.artifact_digests.clone();
    if !protect_registry_manifest(artifacts_dir, &mut protected)? {
        warnings.push("unreadable registry-manifest.json; skipping node-artifacts GC".to_string());
        out.skipped_reason = Some("corrupt_registry_manifest".to_string());
        return Ok(());
    }
    if let Some(release) = release {
        protect_node_release(release, &mut protected);
    }

    sweep_artifacts_cache_and_tmp(
        ctx,
        &art_canon,
        artifacts_dir,
        &mut protected,
        out,
        warnings,
    )?;
    prune_artifact_blobs(
        ctx,
        &art_canon,
        artifacts_dir,
        &protected,
        release,
        out,
        warnings,
    )?;

    // Also clean any non-CAS job-keyed top-level entries under node-artifacts/ outside reserved names.
    for entry in fs::read_dir(artifacts_dir)
        .map_err(|err| format!("read_dir {}: {err}", artifacts_dir.display()))?
    {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let Some((name, path, meta)) =
            verified_child_path(&art_canon, artifacts_dir, &entry.file_name())?
        else {
            continue;
        };
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                "registry-manifest.json" | "sha256" | "blake3" | RELEASE_GC_LOCK_FILE
            )
            || meta.file_type().is_symlink()
        {
            continue;
        }
        let job_id = job_id_of_result_entry(&name);
        if ctx.refs.job_ids.contains(job_id) {
            continue;
        }
        let mtime = max_dir_mtime_no_follow(&path, &meta);
        if age_exceeds(ctx.now, mtime, ctx.retention) {
            let bytes = remove_verified_entry(&art_canon, &path, &meta, ctx.apply)?;
            out.freed_bytes = out.freed_bytes.saturating_add(bytes);
            out.pruned_artifacts.push(name);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // sweep inputs are independent and passed positionally by the GC orchestrator/tests
pub(crate) fn sweep_artifacts(
    artifacts_dir: &Path,
    results_dir: &Path,
    artifact_retention_days: u64,
    apply: bool,
    active_refs: Option<&ActiveRemoteJobRefs>,
    release: Option<&NodeRelease>,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<ArtifactGcOutcome, String> {
    let Some(refs) = active_refs else {
        return Ok(ArtifactGcOutcome {
            skipped_reason: Some("db_unavailable".to_string()),
            ..ArtifactGcOutcome::default()
        });
    };
    let ctx = ArtifactSweepCtx {
        retention: Duration::from_secs(artifact_retention_days.saturating_mul(86_400)),
        apply,
        refs,
        now,
    };
    let mut out = ArtifactGcOutcome::default();
    prune_node_results(&ctx, results_dir, &mut out, warnings)?;
    prune_node_artifacts(&ctx, artifacts_dir, release, &mut out, warnings)?;
    out.pruned_results.sort();
    out.pruned_artifacts.sort();
    Ok(out)
}
