//! The flags of `spawn gc`: the scope, the retention windows and the
//! release directory, each checked against its bounds.

use std::path::PathBuf;

use spawn_postgres::GcPolicy;
use spawn_postgres::gc::MAX_MAX_ROW_DELETES;

use crate::config::{Flags, env_value};

/// Usage text printed by `spawn gc --help` (`main`'s help table reads this).
pub(crate) const USAGE: &str = "\
usage: spawn gc [--apply] [--json] [--db-only | --disk-only] [--rsi-dir <dir>] [--keep-releases <N>] [--queue-retention-days <N>] [--jobs-retention-days <N>] [--artifact-retention-days <N>]
       (systemic auto-GC for stale shards, expired queue leases, bounded DB tables, immutable releases & node artifacts; dry-run by default)";

const DEFAULT_KEEP_RELEASES: usize = 3;
const MIN_KEEP_RELEASES: usize = 2;

const DEFAULT_QUEUE_RETENTION_DAYS: u64 = 14;
const MIN_QUEUE_RETENTION_DAYS: u64 = 1;
const MAX_QUEUE_RETENTION_DAYS: u64 = 365;

const DEFAULT_JOBS_RETENTION_DAYS: u64 = 30;
const MIN_JOBS_RETENTION_DAYS: u64 = 1;
const MAX_JOBS_RETENTION_DAYS: u64 = 365;

const DEFAULT_ARTIFACT_RETENTION_DAYS: u64 = 7;
const MIN_ARTIFACT_RETENTION_DAYS: u64 = 1;
const MAX_ARTIFACT_RETENTION_DAYS: u64 = 3_650;

const MS_PER_DAY: i64 = 86_400_000;

const SWITCHES: &[&str] = &["apply", "json", "db-only", "disk-only"];
const ALLOWED_VALUE_FLAGS: &[&str] = &[
    "rsi-dir",
    "keep-releases",
    "queue-retention-days",
    "jobs-retention-days",
    "artifact-retention-days",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GcScope {
    All,
    DbOnly,
    DiskOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GcOptions {
    pub(super) apply: bool,
    pub(super) json: bool,
    pub(super) scope: GcScope,
    pub(super) rsi_dir: PathBuf,
    pub(super) keep_releases: usize,
    pub(super) queue_retention_days: u64,
    pub(super) jobs_retention_days: u64,
    pub(super) artifact_retention_days: u64,
}

impl GcOptions {
    pub(super) fn db_policy(&self) -> GcPolicy {
        GcPolicy {
            apply: self.apply,
            queue_retention_ms: i64::try_from(self.queue_retention_days)
                .unwrap_or(i64::MAX)
                .saturating_mul(MS_PER_DAY),
            jobs_retention_ms: i64::try_from(self.jobs_retention_days)
                .unwrap_or(i64::MAX)
                .saturating_mul(MS_PER_DAY),
            max_row_deletes: MAX_MAX_ROW_DELETES.min(10_000),
        }
    }
}

pub(super) fn resolve_optional_dir(env_name: &str) -> Result<Option<PathBuf>, String> {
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
    if parsed < min || parsed > max {
        return Err(format!("--{name} {parsed} out of range ({min}..={max})"));
    }
    Ok(parsed)
}

pub(super) fn parse_args(rest: &[String]) -> Result<GcOptions, String> {
    let flags = Flags::parse_with_switches(rest, SWITCHES)?;
    for name in flags.names() {
        if !ALLOWED_VALUE_FLAGS.contains(&name) {
            return Err(format!("unknown flag --{name}"));
        }
    }
    let db_only = flags.switch("db-only");
    let disk_only = flags.switch("disk-only");
    if db_only && disk_only {
        return Err("--db-only and --disk-only cannot be used together".to_string());
    }
    let scope = if db_only {
        GcScope::DbOnly
    } else if disk_only {
        GcScope::DiskOnly
    } else {
        GcScope::All
    };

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

    let keep_releases_u64 = parse_u64_in_range(
        &flags,
        "keep-releases",
        DEFAULT_KEEP_RELEASES as u64,
        MIN_KEEP_RELEASES as u64,
        1_000,
    )?;
    let keep_releases = usize::try_from(keep_releases_u64)
        .map_err(|_| "--keep-releases exceeds platform usize".to_string())?;

    let queue_retention_days = parse_u64_in_range(
        &flags,
        "queue-retention-days",
        DEFAULT_QUEUE_RETENTION_DAYS,
        MIN_QUEUE_RETENTION_DAYS,
        MAX_QUEUE_RETENTION_DAYS,
    )?;
    let jobs_retention_days = parse_u64_in_range(
        &flags,
        "jobs-retention-days",
        DEFAULT_JOBS_RETENTION_DAYS,
        MIN_JOBS_RETENTION_DAYS,
        MAX_JOBS_RETENTION_DAYS,
    )?;
    let artifact_retention_days = parse_u64_in_range(
        &flags,
        "artifact-retention-days",
        DEFAULT_ARTIFACT_RETENTION_DAYS,
        MIN_ARTIFACT_RETENTION_DAYS,
        MAX_ARTIFACT_RETENTION_DAYS,
    )?;

    Ok(GcOptions {
        apply: flags.switch("apply"),
        json: flags.switch("json"),
        scope,
        rsi_dir,
        keep_releases,
        queue_retention_days,
        jobs_retention_days,
        artifact_retention_days,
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
