//! Alert thresholds, intervals, and paths (`SPAWN_ALERT_*`).

use std::path::PathBuf;

use crate::config::env_value;

pub(crate) const DEFAULT_HOST_FAULT_STREAK: u32 = 5;

#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    pub(crate) check_ms: i64,
    pub(crate) undelivered_ms: i64,
    pub(crate) admission_ms: i64,
    pub(crate) judge_down_ms: i64,
    pub(crate) message_taken_ms: i64,
    pub(crate) dump_max_age_ms: i64,
    pub(crate) bundle_max_age_ms: i64,
    pub(crate) memory_low_mb: u64,
    pub(crate) memory_ok_mb: u64,
    pub(crate) load_high_permille: u64,
    pub(crate) load_ok_permille: u64,
    pub(crate) tmpfs_path: PathBuf,
    pub(crate) tmpfs_high_mb: u64,
    pub(crate) tmpfs_ok_mb: u64,
    pub(crate) disk_root: Option<PathBuf>,
    pub(crate) disk_low_gb: u64,
    pub(crate) disk_ok_gb: u64,
    pub(crate) quiet_ms: i64,
    pub(crate) integrator_down_ms: i64,
    pub(crate) controller_behind_ms: i64,
    pub(crate) mission_idle_ms: i64,
    pub(crate) owner_request_ms: i64,
    pub(crate) unverified_ms: i64,
    pub(crate) window_ms: i64,
    pub(crate) test_log: Option<PathBuf>,
    pub(crate) live_log: Option<PathBuf>,
    pub(crate) database_ms: i64,
    pub(crate) database_floor_mb: u64,
    pub(crate) database_ratio: u64,
    pub(crate) test_databases: Vec<(&'static str, Url)>,
    pub(crate) guardrail_ms: i64,
    pub(crate) guardrail_raise_ms: i64,
    pub(crate) guardrail_clear_ms: i64,
    pub(crate) stuck_idle_dwell_ms: i64,
    pub(crate) stuck_quiet_dwell_ms: i64,
    pub(crate) task_stalled_ms: i64,
    pub(crate) revise_stall_ms: i64,
    pub(crate) reported_stall_ms: i64,
    pub(crate) server_error_quiet_ms: i64,
    pub(crate) server_error_log: Option<PathBuf>,
    pub(crate) host_fault_streak: u32,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Url(pub(crate) String);

impl std::fmt::Debug for Url {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Url(..)")
    }
}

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

fn number(name: &str, default: u64, warnings: &mut Vec<String>) -> u64 {
    let Some(text) = env_value(name) else {
        return default;
    };
    text.trim().parse().unwrap_or_else(|_| {
        warnings.push(format!(
            "{name}: {text:?} is not a number of seconds or megabytes; using {default}"
        ));
        default
    })
}

impl Settings {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let secs = |name: &str, default: u64, warnings: &mut Vec<String>| -> i64 {
            number(name, default, warnings)
                .saturating_mul(1000)
                .cast_signed()
        };
        let (message_taken_ms, warning) =
            crate::config::message_taken_bound(env_value("SPAWN_MESSAGE_TAKEN_SECS").as_deref());
        warnings.extend(warning);
        let settings = Self {
            check_ms: secs("SPAWN_ALERT_CHECK_SECS", 30, &mut warnings).max(1),
            undelivered_ms: secs("SPAWN_ALERT_UNDELIVERED_SECS", 300, &mut warnings),
            admission_ms: secs("SPAWN_ALERT_ADMISSION_SECS", 600, &mut warnings),
            judge_down_ms: secs("SPAWN_ALERT_JUDGE_DOWN_SECS", 900, &mut warnings),
            message_taken_ms,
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
            reported_stall_ms: secs("SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS", 7800, &mut warnings),
            server_error_quiet_ms: secs("SPAWN_ALERT_SERVER_ERROR_QUIET_SECS", 1800, &mut warnings),
            server_error_log: spawn_core::server_error::resolve_spool_path(),
            host_fault_streak: DEFAULT_HOST_FAULT_STREAK,
        };
        (settings, warnings)
    }
}
