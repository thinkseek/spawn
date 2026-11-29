//! What `spawn gc` reports: one summary per sweep, as JSON or as text.

use serde::Serialize;
use spawn_postgres::GcSweepOutcome;

use super::host::{HostGcOutcome, print_host_report};

/// Host release, `web-extracted/`, and legacy `web.prev`/`web.pre-symlink` GC summary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReleaseGcOutcome {
    pub(crate) skipped_reason: Option<String>,
    pub(crate) retained_tags: Vec<String>,
    pub(crate) pruned_releases: Vec<String>,
    pub(crate) pruned_web_extracted: Vec<String>,
    pub(crate) pruned_legacy_web: Vec<String>,
    pub(crate) freed_bytes: u64,
}

/// Host `node-artifacts/` and `node-results/` orphan GC summary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ArtifactGcOutcome {
    pub(crate) skipped_reason: Option<String>,
    pub(crate) pruned_results: Vec<String>,
    pub(crate) pruned_artifacts: Vec<String>,
    pub(crate) pruned_cache_entries: usize,
    pub(crate) pruned_tmp_entries: usize,
    pub(crate) freed_bytes: u64,
}

/// Combined systemic auto-GC report emitted by `spawn gc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GcReport {
    pub(crate) dry_run: bool,
    pub(crate) db: Option<GcSweepOutcome>,
    pub(crate) releases: ReleaseGcOutcome,
    pub(crate) artifacts: ArtifactGcOutcome,
    /// The host sweep (`--host`, `--all`); `null` when it did not run.
    pub(super) host: Option<HostGcOutcome>,
    pub(crate) warnings: Vec<String>,
}

pub(super) fn print_human_report(report: &GcReport) {
    println!(
        "spawn gc ({})",
        if report.dry_run { "dry-run" } else { "applied" }
    );
    if let Some(db) = &report.db {
        println!(
            "  db: active_bridges={} stale_shards={} expired_queue_leases={} deleted_queue_rows={} deleted_remote_jobs={} audit_event_id={}",
            db.active_bridges,
            db.stale_shards,
            db.expired_queue_leases,
            db.deleted_queue_rows,
            db.deleted_remote_jobs,
            db.audit_event_id
                .map_or_else(|| "none".to_string(), |id| id.to_string()),
        );
    }
    println!(
        "  releases: retained={} pruned_releases={} pruned_web_extracted={} pruned_legacy_web={} freed_bytes={} skipped={}",
        report.releases.retained_tags.len(),
        report.releases.pruned_releases.len(),
        report.releases.pruned_web_extracted.len(),
        report.releases.pruned_legacy_web.len(),
        report.releases.freed_bytes,
        report.releases.skipped_reason.as_deref().unwrap_or("none"),
    );
    println!(
        "  artifacts: pruned_results={} pruned_artifacts={} pruned_cache={} pruned_tmp={} freed_bytes={} skipped={}",
        report.artifacts.pruned_results.len(),
        report.artifacts.pruned_artifacts.len(),
        report.artifacts.pruned_cache_entries,
        report.artifacts.pruned_tmp_entries,
        report.artifacts.freed_bytes,
        report.artifacts.skipped_reason.as_deref().unwrap_or("none"),
    );
    if let Some(host) = &report.host {
        print_host_report(host);
    }
    for w in &report.warnings {
        eprintln!("spawn gc warning: {w}");
    }
}
