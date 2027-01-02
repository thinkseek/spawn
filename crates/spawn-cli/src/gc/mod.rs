//! `spawn gc`: systemic auto-GC of the database, host releases, node artifacts, and host scratch.

mod host;
mod releases;
#[cfg(test)]
mod tests;

#[cfg(test)]
use self as options;
#[cfg(test)]
use self as report;
#[cfg(test)]
use self::releases as artifacts;
#[cfg(test)]
use self::releases as blobs;
#[cfg(test)]
use self::releases as trash;

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::Serialize;
use spawn_postgres::gc::MAX_MAX_ROW_DELETES;
use spawn_postgres::{GcPolicy, GcSweepOutcome, NodeRelease};

use self::host::{
    HostFacts, HostFlags, HostGcOutcome, Mounts, Ttls, print_host_report, sweep_host,
};
use self::releases::sweep_releases;
pub(crate) use self::releases::{
    ArtifactSweepCtx, acquire_release_gc_lock, collect_digests_from_text, sweep_artifacts,
};
use crate::config::{Flags, env_value, open_store};

pub(crate) const USAGE: &str = "\
usage: spawn gc [--dry-run | --apply] [--json] [--db-only | --disk-only] [--rsi-dir <dir>] [--keep-releases <N>] [--queue-retention-days <N>] [--jobs-retention-days <N>] [--artifact-retention-days <N>] [--telemetry-events-retention-days <N>]
       spawn gc (--host | --all) [--dry-run | --apply] [--json] [--ram-root <dir>] [--ram-ttl-minutes <N>] [--tmp-root <dir>] [--tmp-ttl-hours <N>] [--worktree-root <dir>] [--target-ttl-days <N>]
       (systemic auto-GC for stale shards, expired queue leases, bounded DB tables, immutable releases & node artifacts; dry-run by default;
        --host: the host's own scratch instead, RAM first (spawn-* on /dev/shm), then disk (spawn-* and *-pg* clusters in tmp, worktree target/);
        --all: the standard sweeps, with their flags, then the host's)";

const MS_PER_DAY: i64 = 86_400_000;
const SWITCHES: &[&str] = &[
    "apply",
    "dry-run",
    "json",
    "db-only",
    "disk-only",
    "host",
    "all",
];
const ALLOWED_VALUE_FLAGS: &[&str] = &[
    "rsi-dir",
    "keep-releases",
    "queue-retention-days",
    "jobs-retention-days",
    "artifact-retention-days",
    "telemetry-events-retention-days",
];
const HOST_VALUE_FLAGS: &[&str] = &[
    "ram-root",
    "ram-ttl-minutes",
    "tmp-root",
    "tmp-ttl-hours",
    "worktree-root",
    "target-ttl-days",
];
const SCOPE_SWITCHES: [&str; 4] = ["db-only", "disk-only", "host", "all"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gc) enum GcScope {
    Standard,
    DbOnly,
    DiskOnly,
    Host(HostFlags),
    All(HostFlags),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gc) struct GcOptions {
    pub(super) apply: bool,
    pub(super) json: bool,
    pub(super) scope: GcScope,
    pub(super) rsi_dir: PathBuf,
    pub(super) keep_releases: usize,
    pub(super) queue_retention_days: u64,
    pub(super) jobs_retention_days: u64,
    pub(super) artifact_retention_days: u64,
    pub(super) telemetry_events_retention_days: u64,
}

impl GcOptions {
    fn db_policy(&self) -> GcPolicy {
        let to_ms = |days: u64| {
            i64::try_from(days)
                .unwrap_or(i64::MAX)
                .saturating_mul(MS_PER_DAY)
        };
        GcPolicy {
            apply: self.apply,
            queue_retention_ms: to_ms(self.queue_retention_days),
            jobs_retention_ms: to_ms(self.jobs_retention_days),
            max_row_deletes: MAX_MAX_ROW_DELETES.min(10_000),
            telemetry_event_retention_ms: if self.telemetry_events_retention_days == 0 {
                0
            } else {
                to_ms(self.telemetry_events_retention_days)
            },
            ..GcPolicy::default()
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReleaseGcOutcome {
    pub(crate) skipped_reason: Option<String>,
    pub(crate) retained_tags: Vec<String>,
    pub(crate) pruned_releases: Vec<String>,
    pub(crate) pruned_web_extracted: Vec<String>,
    pub(crate) pruned_legacy_web: Vec<String>,
    pub(crate) freed_bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ArtifactGcOutcome {
    pub(crate) skipped_reason: Option<String>,
    pub(crate) pruned_results: Vec<String>,
    pub(crate) pruned_artifacts: Vec<String>,
    pub(crate) pruned_cache_entries: usize,
    pub(crate) pruned_tmp_entries: usize,
    pub(crate) freed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct GcReport {
    dry_run: bool,
    db: Option<GcSweepOutcome>,
    releases: ReleaseGcOutcome,
    artifacts: ArtifactGcOutcome,
    host: Option<HostGcOutcome>,
    warnings: Vec<String>,
}

fn resolve_optional_dir(env_name: &str) -> Result<Option<PathBuf>, String> {
    let Some(raw) = env_value(env_name) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!("{env_name} must be an absolute path: {trimmed}"));
    }
    Ok(Some(path))
}

fn parse_u64_in_range(
    flags: &Flags,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    let Some(raw) = flags.get(name) else {
        return Ok(default);
    };
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("--{name} must be a whole integer ({min}..={max}), got {raw:?}"))?;
    if !(min..=max).contains(&parsed) {
        return Err(format!("--{name} {parsed} out of range ({min}..={max})"));
    }
    Ok(parsed)
}

fn absolute_dir(flags: &Flags, name: &str) -> Result<Option<PathBuf>, String> {
    let Some(raw) = flags.get(name) else {
        return Ok(None);
    };
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() {
        return Err(format!("--{name} must be an absolute path: {raw}"));
    }
    Ok(Some(path))
}

fn parse_host(flags: &Flags) -> Result<HostFlags, String> {
    let minutes = parse_u64_in_range(flags, "ram-ttl-minutes", 60, 1, 10_080)?;
    let hours = parse_u64_in_range(flags, "tmp-ttl-hours", 24, 1, 8_760)?;
    let days = parse_u64_in_range(flags, "target-ttl-days", 7, 1, 365)?;
    Ok(HostFlags {
        ram_root: absolute_dir(flags, "ram-root")?,
        tmp_root: absolute_dir(flags, "tmp-root")?,
        worktree_root: absolute_dir(flags, "worktree-root")?,
        ttl: Ttls {
            ram: Duration::from_mins(minutes),
            tmp: Duration::from_hours(hours),
            target: Duration::from_hours(days * 24),
        },
    })
}

fn parse_scope(flags: &Flags) -> Result<GcScope, String> {
    let given: Vec<&str> = SCOPE_SWITCHES
        .into_iter()
        .filter(|name| flags.switch(name))
        .collect();
    let scope = match given.as_slice() {
        [] => GcScope::Standard,
        ["db-only"] => GcScope::DbOnly,
        ["disk-only"] => GcScope::DiskOnly,
        ["host"] => GcScope::Host(parse_host(flags)?),
        ["all"] => GcScope::All(parse_host(flags)?),
        [first, second, ..] => {
            return Err(format!("--{first} and --{second} cannot be used together"));
        }
        [other] => return Err(format!("unknown scope --{other}")),
    };
    if !matches!(scope, GcScope::Host(_) | GcScope::All(_))
        && let Some(name) = HOST_VALUE_FLAGS.iter().find(|n| flags.get(n).is_some())
    {
        return Err(format!("--{name} needs --host or --all"));
    }
    Ok(scope)
}

pub(in crate::gc) fn parse_args(rest: &[String]) -> Result<GcOptions, String> {
    let flags = Flags::parse_with_switches(rest, SWITCHES)?;
    for name in flags.names() {
        if !ALLOWED_VALUE_FLAGS.contains(&name) && !HOST_VALUE_FLAGS.contains(&name) {
            return Err(format!("unknown flag --{name}"));
        }
    }
    if flags.switch("apply") && flags.switch("dry-run") {
        return Err("--dry-run and --apply cannot be used together".to_string());
    }
    let scope = parse_scope(&flags)?;
    let rsi_dir = match flags.get("rsi-dir") {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("--rsi-dir must not be empty".to_string());
            }
            PathBuf::from(trimmed)
        }
        None => resolve_default_rsi_dir()?,
    };
    if !rsi_dir.is_absolute() {
        return Err(format!(
            "--rsi-dir must be an absolute path: {}",
            rsi_dir.display()
        ));
    }
    let keep_releases = usize::try_from(parse_u64_in_range(&flags, "keep-releases", 3, 2, 1_000)?)
        .map_err(|_| "--keep-releases exceeds platform usize".to_string())?;
    Ok(GcOptions {
        apply: flags.switch("apply"),
        json: flags.switch("json"),
        scope,
        rsi_dir,
        keep_releases,
        queue_retention_days: parse_u64_in_range(&flags, "queue-retention-days", 14, 1, 365)?,
        jobs_retention_days: parse_u64_in_range(&flags, "jobs-retention-days", 30, 1, 365)?,
        artifact_retention_days: parse_u64_in_range(
            &flags,
            "artifact-retention-days",
            7,
            1,
            3_650,
        )?,
        telemetry_events_retention_days: parse_u64_in_range(
            &flags,
            "telemetry-events-retention-days",
            14,
            0,
            365,
        )?,
    })
}

fn resolve_default_rsi_dir() -> Result<PathBuf, String> {
    if let Some(dir) = resolve_optional_dir("SPAWN_RSI_DIR")? {
        return Ok(dir);
    }
    let home = env_value("HOME")
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "HOME or --rsi-dir is required for host disk GC".to_string())?;
    let home_path = PathBuf::from(&home);
    if !home_path.is_absolute() {
        return Err(format!("HOME must be an absolute path: {home}"));
    }
    Ok(home_path.join(".local/share/spawn-rsi"))
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let options = parse_args(rest)?;
    let now = SystemTime::now();
    let mut warnings = Vec::new();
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
                ..Default::default()
            },
            ArtifactGcOutcome {
                skipped_reason: skipped(),
                ..Default::default()
            },
        )
    } else {
        standard_sweeps(&options, now, &mut warnings)?
    };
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
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| format!("serialize gc report: {err}"))?
        );
    } else {
        print_human_report(&report);
    }
    Ok(0)
}

fn standard_sweeps(
    options: &GcOptions,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> Result<(Option<GcSweepOutcome>, ReleaseGcOutcome, ArtifactGcOutcome), String> {
    let db_only = matches!(options.scope, GcScope::DbOnly);
    let disk_only = matches!(options.scope, GcScope::DiskOnly);
    let artifacts_dir = resolve_optional_dir("SPAWN_NODE_ARTIFACTS")?
        .unwrap_or_else(|| options.rsi_dir.join("node-artifacts"));
    let _release_gc_lock = (!db_only && !disk_only)
        .then(|| acquire_release_gc_lock(&artifacts_dir))
        .transpose()?;
    let mut node_release: Option<NodeRelease> = None;
    let (db_outcome, active_refs) = if disk_only {
        (None, Err("disk_only_mode"))
    } else {
        let store = open_store()?;
        let sweep = store
            .gc_sweep(&options.db_policy())
            .map_err(|err| format!("spawn_gc_sweep failed: {err}"))?;
        if db_only {
            (Some(sweep), Err("db_only_mode"))
        } else {
            match store.node_release() {
                Ok(release) => node_release = release,
                Err(err) => warnings.push(format!(
                    "failed to read active node release; release blobs rely on other protection: {err}"
                )),
            }
            match store.active_remote_job_refs() {
                Ok(refs) => (Some(sweep), Ok(refs)),
                Err(err) => {
                    warnings.push(format!(
                        "failed to query active remote jobs; skipping artifact GC fail-closed: {err}"
                    ));
                    (Some(sweep), Err("db_unavailable"))
                }
            }
        }
    };
    let releases = if db_only {
        ReleaseGcOutcome {
            skipped_reason: Some("db_only_mode".to_string()),
            ..Default::default()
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
    let artifacts = match active_refs {
        Err(skip_reason) => ArtifactGcOutcome {
            skipped_reason: Some(skip_reason.to_string()),
            ..Default::default()
        },
        Ok(refs) => {
            let results_dir = resolve_optional_dir("SPAWN_NODE_RESULTS")?
                .unwrap_or_else(|| options.rsi_dir.join("node-results"));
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
            let ctx = ArtifactSweepCtx {
                retention: Duration::from_secs(
                    options.artifact_retention_days.saturating_mul(86_400),
                ),
                apply: options.apply,
                refs: &refs,
                now,
            };
            sweep_artifacts(
                &artifacts_dir,
                &results_dir,
                &ctx,
                node_release.as_ref(),
                warnings,
            )?
        }
    };
    Ok((db_outcome, releases, artifacts))
}

fn print_human_report(report: &GcReport) {
    println!(
        "spawn gc ({})",
        if report.dry_run { "dry-run" } else { "applied" }
    );
    if let Some(db) = &report.db {
        println!(
            "  db: active_bridges={} stale_shards={} expired_queue_leases={} deleted_queue_rows={} deleted_remote_jobs={} deleted_notice_rows={} deleted_telemetry_event_rows={} audit_event_id={}",
            db.active_bridges,
            db.stale_shards,
            db.expired_queue_leases,
            db.deleted_queue_rows,
            db.deleted_remote_jobs,
            db.deleted_notice_rows,
            db.deleted_telemetry_event_rows,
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
