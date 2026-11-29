//! `spawn gc`: the systemic auto-GC of the database, the host's immutable
//! releases and its node artifacts (dry-run unless `--apply`).
//!
//! Modules, lowest first (acyclic): `paths` (no-follow path checks, sizes,
//! ages and removal), `retained` (what release GC must keep: the upgrade
//! lock it yields to and the retained tags), `trash` (`.gc-trash-*`
//! staging), `releases`, `blobs` (the node-artifacts content store),
//! `artifacts`, `options` (the flags) and `report`; this file runs them.

mod artifacts;
mod blobs;
mod options;
mod paths;
mod releases;
mod report;
mod retained;
mod trash;

#[cfg(test)]
mod tests;

use std::time::SystemTime;

use artifacts::sweep_artifacts;
use options::{GcScope, parse_args, resolve_optional_dir};
use releases::sweep_releases;
use report::{ArtifactGcOutcome, GcReport, ReleaseGcOutcome, print_human_report};

use crate::config::open_store;

pub(crate) use options::USAGE;

/// Entrypoint for `spawn gc`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let options = parse_args(rest)?;
    let now = SystemTime::now();
    let mut warnings = Vec::new();

    let (db_outcome, active_refs, artifact_skip_fallback) = match options.scope {
        GcScope::DiskOnly => (None, None, Some("disk_only_mode".to_string())),
        GcScope::All | GcScope::DbOnly => {
            let store = open_store()?;
            let policy = options.db_policy();
            let sweep = store
                .gc_sweep(&policy)
                .map_err(|err| format!("spawn_gc_sweep failed: {err}"))?;
            if options.scope == GcScope::DbOnly {
                (Some(sweep), None, Some("db_only_mode".to_string()))
            } else {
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
        }
    };

    let releases = if options.scope == GcScope::DbOnly {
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
            &mut warnings,
        )?
    };

    let artifacts = if let Some(skip_reason) = artifact_skip_fallback {
        ArtifactGcOutcome {
            skipped_reason: Some(skip_reason),
            ..ArtifactGcOutcome::default()
        }
    } else {
        let artifacts_dir = resolve_optional_dir("SPAWN_NODE_ARTIFACTS")?
            .unwrap_or_else(|| options.rsi_dir.join("node-artifacts"));
        let results_dir = resolve_optional_dir("SPAWN_NODE_RESULTS")?
            .unwrap_or_else(|| options.rsi_dir.join("node-results"));
        sweep_artifacts(
            &artifacts_dir,
            &results_dir,
            options.artifact_retention_days,
            options.apply,
            active_refs.as_ref(),
            now,
            &mut warnings,
        )?
    };

    let report = GcReport {
        dry_run: !options.apply,
        db: db_outcome,
        releases,
        artifacts,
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
