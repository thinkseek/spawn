//! The flags of `spawn gc`: the scope (the host sweep's flags with it),
//! the retention windows and the release directory, each checked against
//! its bounds.

use std::path::PathBuf;
use std::time::Duration;

use spawn_postgres::GcPolicy;
use spawn_postgres::gc::MAX_MAX_ROW_DELETES;

use super::host::{HostFlags, Ttls};
use crate::config::{Flags, env_value};

/// Usage text printed by `spawn gc --help` (`main`'s help table reads this).
pub(crate) const USAGE: &str = "\
usage: spawn gc [--dry-run | --apply] [--json] [--db-only | --disk-only] [--rsi-dir <dir>] [--keep-releases <N>] [--queue-retention-days <N>] [--jobs-retention-days <N>] [--artifact-retention-days <N>]
       spawn gc (--host | --all) [--dry-run | --apply] [--json] [--ram-root <dir>] [--ram-ttl-minutes <N>] [--tmp-root <dir>] [--tmp-ttl-hours <N>] [--worktree-root <dir>] [--target-ttl-days <N>]
       (systemic auto-GC for stale shards, expired queue leases, bounded DB tables, immutable releases & node artifacts; dry-run by default;
        --host: the host's own scratch instead, RAM first (spawn-* on /dev/shm), then disk (spawn-* and *-pg* clusters in tmp, worktree target/);
        --all: the standard sweeps, with their flags, then the host's)";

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

const DEFAULT_RAM_TTL_MINUTES: u64 = 60;
const MAX_RAM_TTL_MINUTES: u64 = 10_080;
const DEFAULT_TMP_TTL_HOURS: u64 = 24;
const MAX_TMP_TTL_HOURS: u64 = 8_760;
const DEFAULT_TARGET_TTL_DAYS: u64 = 7;
const MAX_TARGET_TTL_DAYS: u64 = 365;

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
];

/// The value flags only the host sweep (`--host`, `--all`) takes.
const HOST_VALUE_FLAGS: &[&str] = &[
    "ram-root",
    "ram-ttl-minutes",
    "tmp-root",
    "tmp-ttl-hours",
    "worktree-root",
    "target-ttl-days",
];

/// The scope switches, at most one of which is given.
const SCOPE_SWITCHES: [&str; 4] = ["db-only", "disk-only", "host", "all"];

/// What a run sweeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GcScope {
    /// No scope switch: the database, the releases and the node artifacts.
    Standard,
    /// `--db-only`: the database alone.
    DbOnly,
    /// `--disk-only`: the releases (node artifacts need the database).
    DiskOnly,
    /// `--host`: the host's own scratch alone.
    Host(HostFlags),
    /// `--all`: the standard sweeps, then the host's.
    All(HostFlags),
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

/// An absolute path flag, when given.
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

/// The host sweep's flags.
fn parse_host(flags: &Flags) -> Result<HostFlags, String> {
    let minutes = parse_u64_in_range(
        flags,
        "ram-ttl-minutes",
        DEFAULT_RAM_TTL_MINUTES,
        1,
        MAX_RAM_TTL_MINUTES,
    )?;
    let hours = parse_u64_in_range(
        flags,
        "tmp-ttl-hours",
        DEFAULT_TMP_TTL_HOURS,
        1,
        MAX_TMP_TTL_HOURS,
    )?;
    let days = parse_u64_in_range(
        flags,
        "target-ttl-days",
        DEFAULT_TARGET_TTL_DAYS,
        1,
        MAX_TARGET_TTL_DAYS,
    )?;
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

/// The scope the switches name, at most one of them.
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
        && let Some(name) = HOST_VALUE_FLAGS
            .iter()
            .find(|name| flags.get(name).is_some())
    {
        return Err(format!("--{name} needs --host or --all"));
    }
    Ok(scope)
}

pub(super) fn parse_args(rest: &[String]) -> Result<GcOptions, String> {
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
