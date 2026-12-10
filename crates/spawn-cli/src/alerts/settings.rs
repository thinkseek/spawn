//! The thresholds, bounds and paths the step runs with (`SPAWN_ALERT_*`),
//! read once at the configuration boundary.

use std::path::PathBuf;

use crate::config::env_value;

/// Consecutive `task.gated` `host_fault` verdicts in one mission run before
/// the `host_fault_streak` backstop alert fires. Hardcoded on purpose: the
/// Owner direction is to cut alert configuration surface, and this is a
/// safety-net count (not a tuning knob). The existing host-fault machinery
/// does not halt a mission on these verdicts: `HALT_AFTER = 3` in
/// `crate::integrate` applies only to consecutive `gate_rejections` and
/// `gate_aborts` (the `mission_halted` path), and plain `gate_host_faults`
/// "counts toward no halt" (`spawn-postgres/sql/schema.sql`). Plain host
/// faults do drive doubling backoff and one supervisor escalation at
/// `HOST_FAULT_ESCALATE_AT = 2`, and a self-disagreeing base raises the
/// `base_disagrees` alert at `BASE_DISAGREES_ALERT_AT = 3`; the
/// `evidence: "main_red"` path behind the 2026-12-01 19-verdict stall
/// increments no counter and escalates not at all. Five sits above the
/// transient 1-4 verdict blips and both real escalation points, and wakes
/// someone at the fifth verdict (~15 h into the measured cadence) instead
/// of the nineteenth (~69.5 h). Tests inject other values through the
/// `Settings` literal; no `SPAWN_ALERT_*` env reader exists for it
/// (ADR-013).
pub(crate) const DEFAULT_HOST_FAULT_STREAK: u32 = 5;

/// The thresholds, bounds and paths the step runs with (`SPAWN_ALERT_*`).
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// How often the host and the logs are read.
    pub(crate) check_ms: i64,
    /// How long a task may stay assigned with its agent free.
    pub(crate) undelivered_ms: i64,
    /// How long an admission may wait.
    pub(crate) admission_ms: i64,
    /// How long the model judge may answer no call.
    pub(crate) judge_down_ms: i64,
    /// How long a message may go untaken (SPAWN_MESSAGE_TAKEN_SECS).
    pub(crate) message_taken_ms: i64,
    /// The dump's and the bundle's schedules, with room for one late run.
    pub(crate) dump_max_age_ms: i64,
    pub(crate) bundle_max_age_ms: i64,
    /// MemAvailable under this, and the margin it clears at.
    pub(crate) memory_low_mb: u64,
    pub(crate) memory_ok_mb: u64,
    /// The 15-minute load at or over this share of the host's cores, in
    /// per-mille (`load_high`; 0 reads no load), and the share it clears under.
    pub(crate) load_high_permille: u64,
    pub(crate) load_ok_permille: u64,
    /// The filesystem watched, over this, and the margin it clears under.
    pub(crate) tmpfs_path: PathBuf,
    pub(crate) tmpfs_high_mb: u64,
    pub(crate) tmpfs_ok_mb: u64,
    /// The workspace root, whose filesystem's free space is watched
    /// (`disk_low`); none, nothing read.
    pub(crate) disk_root: Option<PathBuf>,
    /// Free space under this many GiB (0: never read), and the margin it
    /// clears at.
    pub(crate) disk_low_gb: u64,
    pub(crate) disk_ok_gb: u64,
    /// How long a crash line clears itself by silence.
    pub(crate) quiet_ms: i64,
    /// How long no integrator may hold its lock while reported work waits
    /// (0: never alerted).
    pub(crate) integrator_down_ms: i64,
    /// How long a mission's main may be ahead of its controller while a
    /// task waits for it (0: never alerted).
    pub(crate) controller_behind_ms: i64,
    /// How long a mission that takes its work from an objective backlog may
    /// have no task in work (0: never alerted).
    pub(crate) mission_idle_ms: i64,
    /// How long an owner's landing request may have no outcome (0: never
    /// alerted).
    pub(crate) owner_request_ms: i64,
    /// How long a landed objective may stay unverified (0: never alerted,
    /// nothing read).
    pub(crate) unverified_ms: i64,
    /// The window `spawn alerts --once` shows.
    pub(crate) window_ms: i64,
    /// The two database logs, when named.
    pub(crate) test_log: Option<PathBuf>,
    pub(crate) live_log: Option<PathBuf>,
    /// How often the databases' sizes are read (`database_size`).
    pub(crate) database_ms: i64,
    /// A database under this is never alerted, whatever its ratio.
    pub(crate) database_floor_mb: u64,
    /// A database over this many times the live log's bytes is alerted.
    pub(crate) database_ratio: u64,
    /// The gates' test database (`SPAWN_TEST_DATABASE_URL`) and the
    /// engines' (`SPAWN_FLEET_TEST_DATABASE_URL`), when set.
    pub(crate) test_databases: Vec<(&'static str, Url)>,
    /// How often the Core lines figures are read (`guardrail_out_of_range`).
    pub(crate) guardrail_ms: i64,
    /// How long a figure must stay out of its range before it raises.
    pub(crate) guardrail_raise_ms: i64,
    /// How long it must stay back before its alert clears.
    pub(crate) guardrail_clear_ms: i64,
    /// Minimum dwell time at `turn_stopped_idle` before `agent_stuck` fires.
    pub(crate) stuck_idle_dwell_ms: i64,
    /// Minimum dwell time at `quiet_live` before `agent_stuck` fires.
    pub(crate) stuck_quiet_dwell_ms: i64,
    /// How long a delivered task may stay silent without engine output before
    /// `task_stalled` fires (0: never checked).
    pub(crate) task_stalled_ms: i64,
    /// How long a task may stay in `revise` with no new `task.delivered`
    /// (the worker's rework) before `task_revise_stalled` fires
    /// (`SPAWN_ALERT_TASK_REVISE_STALL_SECS`, default 3600 s; 0: never
    /// checked).
    pub(crate) revise_stall_ms: i64,
    /// How long a gated mission's task may stay `reported` with no gate
    /// verdict moving it out before `task_gate_wait_stalled` fires
    /// (`SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS`, default 7800 s = 130 min;
    /// 0: never checked). The default sits above the integrator's
    /// `SPAWN_GATE_WALL_CLOCK_MINUTES` (120 min) gate wall clock so a gate
    /// still inside its own budget is not alerted as stalled; only a wait
    /// that outlasts the gate's whole wall-clock budget fires.
    pub(crate) reported_stall_ms: i64,
    /// How long a `server_error` shape must have no new spool record before
    /// its alert clears by silence (`SPAWN_ALERT_SERVER_ERROR_QUIET_SECS`,
    /// default 1800 s).
    pub(crate) server_error_quiet_ms: i64,
    /// The redacted server-error JSONL spool the `server_error` condition
    /// tails (`SPAWN_SERVER_ERRORS_LOG`; the core helper's per-user default
    /// state path when the variable is unset).
    pub(crate) server_error_log: Option<PathBuf>,
    /// Consecutive `host_fault` gate verdicts in one mission run at which
    /// `host_fault_streak` fires ([`DEFAULT_HOST_FAULT_STREAK`]); injected,
    /// never read from the environment.
    pub(crate) host_fault_streak: u32,
}

/// A database URL, which holds a password: never shown, not even by
/// `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Url(pub(crate) String);

impl std::fmt::Debug for Url {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Url(..)")
    }
}

/// The test databases the step reads, by role, from the environment: the
/// gates' (`SPAWN_TEST_DATABASE_URL`, "test") first, then the engines'
/// (`SPAWN_FLEET_TEST_DATABASE_URL`, "fleet_test"), each when set.
pub(crate) fn test_database_urls() -> Vec<(&'static str, Url)> {
    [
        ("test", "SPAWN_TEST_DATABASE_URL"),
        ("fleet_test", "SPAWN_FLEET_TEST_DATABASE_URL"),
    ]
    .into_iter()
    .filter_map(|(role, name)| {
        env_value(name)
            .filter(|url| !url.trim().is_empty())
            .map(|url| (role, Url(url)))
    })
    .collect()
}

/// A number from `SPAWN_ALERT_*`, its default when unset, or its default
/// and one line saying it cannot be read (said once, at start).
fn number(name: &str, default: u64, warnings: &mut Vec<String>) -> u64 {
    match env_value(name) {
        None => default,
        Some(text) => {
            if let Ok(value) = text.trim().parse() {
                value
            } else {
                warnings.push(format!(
                    "{name}: {text:?} is not a number of seconds or megabytes; using {default}"
                ));
                default
            }
        }
    }
}

impl Settings {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let secs = |name: &str, default: u64, warnings: &mut Vec<String>| -> i64 {
            number(name, default, warnings)
                .saturating_mul(1000)
                .cast_signed()
        };
        let settings = Self {
            check_ms: secs("SPAWN_ALERT_CHECK_SECS", 30, &mut warnings).max(1),
            undelivered_ms: secs("SPAWN_ALERT_UNDELIVERED_SECS", 300, &mut warnings),
            admission_ms: secs("SPAWN_ALERT_ADMISSION_SECS", 600, &mut warnings),
            judge_down_ms: secs("SPAWN_ALERT_JUDGE_DOWN_SECS", 900, &mut warnings),
            message_taken_ms: {
                let (bound, warning) = crate::config::message_taken_bound(
                    env_value("SPAWN_MESSAGE_TAKEN_SECS").as_deref(),
                );
                warnings.extend(warning);
                bound
            },
            dump_max_age_ms: secs("SPAWN_ALERT_BACKUP_DUMP_MAX_AGE_SECS", 7200, &mut warnings),
            bundle_max_age_ms: secs(
                "SPAWN_ALERT_BACKUP_BUNDLE_MAX_AGE_SECS",
                93_600,
                &mut warnings,
            ),
            memory_low_mb: number("SPAWN_ALERT_MEMORY_LOW_MB", 4096, &mut warnings),
            memory_ok_mb: number("SPAWN_ALERT_MEMORY_OK_MB", 8192, &mut warnings),
            load_high_permille: number("SPAWN_ALERT_LOAD_HIGH_PERMILLE", 900, &mut warnings),
            load_ok_permille: number("SPAWN_ALERT_LOAD_OK_PERMILLE", 750, &mut warnings),
            tmpfs_path: env_value("SPAWN_ALERT_TMPFS_PATH")
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from),
            tmpfs_high_mb: number("SPAWN_ALERT_TMPFS_HIGH_MB", 8000, &mut warnings),
            tmpfs_ok_mb: number("SPAWN_ALERT_TMPFS_OK_MB", 6000, &mut warnings),
            disk_root: env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from),
            disk_low_gb: number("SPAWN_ALERT_DISK_LOW_GB", 0, &mut warnings),
            disk_ok_gb: number("SPAWN_ALERT_DISK_OK_GB", 45, &mut warnings),
            quiet_ms: secs("SPAWN_ALERT_PG_QUIET_SECS", 900, &mut warnings),
            integrator_down_ms: secs("SPAWN_ALERT_INTEGRATOR_DOWN_SECS", 300, &mut warnings),
            controller_behind_ms: secs("SPAWN_ALERT_CONTROLLER_BEHIND_SECS", 1800, &mut warnings),
            mission_idle_ms: secs("SPAWN_ALERT_MISSION_IDLE_SECS", 900, &mut warnings),
            owner_request_ms: secs("SPAWN_ALERT_OWNER_REQUEST_SECS", 3600, &mut warnings),
            unverified_ms: secs("SPAWN_ALERT_UNVERIFIED_SECS", 86_400, &mut warnings),
            window_ms: secs("SPAWN_ALERT_WINDOW_SECS", 86_400, &mut warnings),
            test_log: env_value("SPAWN_TEST_DATABASE_LOG").map(PathBuf::from),
            live_log: env_value("SPAWN_DATABASE_LOG").map(PathBuf::from),
            database_ms: secs("SPAWN_ALERT_DATABASE_SECS", 600, &mut warnings),
            database_floor_mb: number("SPAWN_ALERT_DATABASE_FLOOR_MB", 1024, &mut warnings),
            database_ratio: number("SPAWN_ALERT_DATABASE_RATIO", 10, &mut warnings),
            test_databases: test_database_urls(),
            guardrail_ms: secs("SPAWN_ALERT_GUARDRAIL_SECS", 300, &mut warnings),
            guardrail_raise_ms: secs("SPAWN_GUARDRAIL_RAISE_SECS", 7200, &mut warnings),
            guardrail_clear_ms: secs("SPAWN_GUARDRAIL_CLEAR_SECS", 3600, &mut warnings),
            stuck_idle_dwell_ms: secs("SPAWN_ALERT_STUCK_IDLE_DWELL_SECS", 60, &mut warnings),
            stuck_quiet_dwell_ms: secs("SPAWN_ALERT_STUCK_QUIET_DWELL_SECS", 180, &mut warnings),
            task_stalled_ms: secs("SPAWN_ALERT_TASK_STALLED_SECS", 1200, &mut warnings),
            revise_stall_ms: secs("SPAWN_ALERT_TASK_REVISE_STALL_SECS", 3600, &mut warnings),
            // 7800 s = 130 min: one 120-min gate wall clock
            // (`SPAWN_GATE_WALL_CLOCK_MINUTES`) plus margin, so the
            // gate-wait alert fires only once a reported task has outlasted
            // a gate's entire allowed run.
            reported_stall_ms: secs("SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS", 7800, &mut warnings),
            server_error_quiet_ms: secs("SPAWN_ALERT_SERVER_ERROR_QUIET_SECS", 1800, &mut warnings),
            // The one resolver shared with the writer bootstrap
            // (`install_default`): trimmed `SPAWN_SERVER_ERRORS_LOG` or the
            // default `$HOME/.local/share/spawn-rsi/server-errors.jsonl`.
            server_error_log: spawn_core::server_error::resolve_spool_path(),
            // Fixed safety-net threshold; deliberately no env knob.
            host_fault_streak: DEFAULT_HOST_FAULT_STREAK,
        };
        (settings, warnings)
    }
}
