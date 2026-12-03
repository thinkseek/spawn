//! `spawn gc`: the systemic auto-GC of the database, the host's immutable
//! releases and its node artifacts, and (`--host`, `--all`) the host's own
//! scratch in RAM and on disk (dry-run unless `--apply`).
//!
//! Modules, lowest first (acyclic): `paths` (no-follow path checks, sizes,
//! ages and removal), `retained` (what release GC must keep: the upgrade
//! lock it yields to and the retained tags), `trash` (`.gc-trash-*`
//! staging), `releases`, `blobs` (the node-artifacts content store),
//! `artifacts`, `host` (the host sweep), `options` (the flags) and
//! `report`; this file runs them.

mod artifacts;
mod blobs;
mod host;
mod options;
mod paths;
mod releases;
mod report;
mod retained;
mod trash;

#[cfg(test)]
mod tests;

use std::time::SystemTime;

// R3 P1#2: the publish path (`nodes::release`) and the focused GC tests reach
// the same serialization lock and sweep entry through these crate-visible
// re-exports; the modules themselves stay private to `gc`.
pub(crate) use artifacts::sweep_artifacts;
pub(crate) use blobs::acquire_release_gc_lock;
use host::{HostFacts, Mounts, sweep_host};
use options::{GcOptions, GcScope, parse_args, resolve_optional_dir};
use releases::sweep_releases;
use report::{ArtifactGcOutcome, GcReport, ReleaseGcOutcome, print_human_report};
use spawn_postgres::{GcSweepOutcome, NodeRelease};

use crate::config::open_store;

pub(crate) use options::USAGE;

/// Entrypoint for `spawn gc`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let options = parse_args(rest)?;
    let now = SystemTime::now();
    let mut warnings = Vec::new();

    // The host plan is resolved (its roots checked) before anything is
    // swept: a bad `--ram-root` refuses the whole run.
    let host = match &options.scope {
        GcScope::Host(flags) | GcScope::All(flags) => {
            Some(flags.resolve(&options.rsi_dir, &Mounts::read())?)
        }
        GcScope::Standard | GcScope::DbOnly | GcScope::DiskOnly => None,
    };

    let (db, releases, artifacts) = if matches!(options.scope, GcScope::Host(_)) {
        let skipped = || Some("host_only_mode".to_string());
        (
            None,
            ReleaseGcOutcome {
                skipped_reason: skipped(),
                ..ReleaseGcOutcome::default()
            },
            ArtifactGcOutcome {
                skipped_reason: skipped(),
                ..ArtifactGcOutcome::default()
            },
        )
    } else {
        standard_sweeps(&options, now, &mut warnings)?
    };

    // The host's facts (its processes, mounts, pressure) are read just
    // before its sweep, after the standard sweeps.
    let host =
        host.map(|plan| sweep_host(&plan, &HostFacts::read(), options.apply, now, &mut warnings));

    let report = GcReport {
        dry_run: !options.apply,
        db,
        releases,
        artifacts,
        host,
        warnings,
    };

    if options.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| format!("serialize gc report: {err}"))?;
        println!("{json}");
    } else {
        print_human_report(&report);
    }
    Ok(0)
}

/// The database, the releases and the node artifacts, as the scope has
/// them.
fn standard_sweeps(
    options: &GcOptions,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<(Option<GcSweepOutcome>, ReleaseGcOutcome, ArtifactGcOutcome), String> {
    let db_only = matches!(options.scope, GcScope::DbOnly);
    let disk_only = matches!(options.scope, GcScope::DiskOnly);
    // R3 P1#2: resolve the CAS root and take the publish/GC serialization
    // lock BEFORE any Postgres connection. Every scope that runs the node
    // artifact sweep (Standard/All) reads the protected release digest from
    // Postgres and then unlinks blobs; the publish path takes the same
    // `.release-gc.lock` before its DB ledger commit. Uniform file-lock ->
    // DB ordering in both paths makes the race closure deadlock-free. The
    // guard is held until this function returns, covering the DB reads, the
    // late ledger re-read and the whole sweep. DbOnly/DiskOnly never touch
    // the CAS blob store, so they do not take the lock.
    let artifacts_dir = resolve_optional_dir("SPAWN_NODE_ARTIFACTS")?
        .unwrap_or_else(|| options.rsi_dir.join("node-artifacts"));
    let _release_gc_lock = if !db_only && !disk_only {
        Some(blobs::acquire_release_gc_lock(&artifacts_dir)?)
    } else {
        None
    };
    // The active fleet release (Issue #350) adds its staged node binaries to
    // the blob protected set. A read failure degrades to the job-refs and
    // manifest protection rather than failing the whole GC run.
    let mut node_release: Option<NodeRelease> = None;
    let (db_outcome, active_refs, artifact_skip_fallback) = if disk_only {
        (None, None, Some("disk_only_mode".to_string()))
    } else {
        let store = open_store()?;
        let policy = options.db_policy();
        let sweep = store
            .gc_sweep(&policy)
            .map_err(|err| format!("spawn_gc_sweep failed: {err}"))?;
        if db_only {
            (Some(sweep), None, Some("db_only_mode".to_string()))
        } else {
            match store.node_release() {
                Ok(release) => node_release = release,
                Err(err) => warnings.push(format!(
                    "failed to read active node release; release blobs rely on other protection: {err}"
                )),
            }
            match store.active_remote_job_refs() {
                Ok(refs) => (Some(sweep), Some(refs), None),
                Err(err) => {
                    warnings.push(format!(
                        "failed to query active remote jobs; skipping artifact GC fail-closed: {err}"
                    ));
                    (Some(sweep), None, Some("db_unavailable".to_string()))
                }
            }
        }
    };

    let releases = if db_only {
        ReleaseGcOutcome {
            skipped_reason: Some("db_only_mode".to_string()),
            ..ReleaseGcOutcome::default()
        }
    } else {
        sweep_releases(
            &options.rsi_dir,
            options.keep_releases,
            options.apply,
            now,
            warnings,
        )?
    };

    let artifacts = if let Some(skip_reason) = artifact_skip_fallback {
        ArtifactGcOutcome {
            skipped_reason: Some(skip_reason),
            ..ArtifactGcOutcome::default()
        }
    } else {
        // `artifacts_dir` was resolved and the `.release-gc.lock` taken
        // before the DB block above; reuse the same path here.
        let results_dir = resolve_optional_dir("SPAWN_NODE_RESULTS")?
            .unwrap_or_else(|| options.rsi_dir.join("node-results"));
        // P1#5: re-read the active release ledger immediately before the blob
        // sweep. The first read above happens before the (potentially slow)
        // release-directory GC; a publish racing this run could reuse an old
        // expired CAS blob. The reuse path refreshes the blob mtime,
        // `prune_artifact_blobs` re-checks release digests at the unlink
        // site and re-stats mtime, and this fresh snapshot shrinks the
        // protection-set window. A failed late read keeps the earlier one.
        match open_store() {
            Ok(late_store) => match late_store.node_release() {
                Ok(latest) => node_release = latest,
                Err(err) => warnings.push(format!(
                    "late read of active node release failed; using earlier snapshot: {err}"
                )),
            },
            Err(err) => warnings.push(format!(
                "late store open for node release re-check failed; using earlier snapshot: {err}"
            )),
        }
        sweep_artifacts(
            &artifacts_dir,
            &results_dir,
            options.artifact_retention_days,
            options.apply,
            active_refs.as_ref(),
            node_release.as_ref(),
            now,
            warnings,
        )?
    };
    Ok((db_outcome, releases, artifacts))
}
