//! The host's room, measured before a gate starts ([`Room`]): disk, memory
//! and the test database.

use super::env::env_value;
use super::pg_url::{server_of, without_password};
use super::shortfall::{RoomFailure, Shortfall};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

/// The gate's floor when SPAWN_GATE_MIN_FREE_GB is unset (scripts/disk.sh).
pub(super) const DEFAULT_MIN_FREE_GB: u64 = 10;

/// The integrator's floor on available memory when
/// SPAWN_GATE_MIN_FREE_MEMORY_MB is unset, in MiB.
const DEFAULT_MIN_FREE_MEMORY_MB: u64 = 2048;

/// How long the test database has to connect, and then to run the parallel
/// query ([`Room`]).
const DATABASE_PROBE_LIMIT: Duration = Duration::from_secs(10);

/// Free KiB of the filesystem holding a path, as this host reports it now.
pub(super) fn measured_free_kb(path: &Path) -> Option<u64> {
    crate::disk::free_bytes(path).ok().map(|bytes| bytes / 1024)
}

/// MiB of memory this host has available now: `MemAvailable` of
/// /proc/meminfo.
fn measured_available_mb() -> Option<u64> {
    available_mb(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// The `MemAvailable` line of a /proc/meminfo text, in whole MiB.
pub(super) fn available_mb(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let mut words = line.split_whitespace();
    let kib: u64 = words.next()?.parse().ok()?;
    matches!(words.next(), None | Some("kB")).then_some(kib / 1024)
}

/// The test database's probe, as `spawn integrate` runs it.
fn probed_database(url: &str) -> Result<(), spawn_postgres::ProbeFailure> {
    spawn_postgres::parallel_query_probe_with_passfile(
        url,
        DATABASE_PROBE_LIMIT,
        crate::config::pg_passfile().as_deref(),
    )
}

/// Free KiB of the filesystem holding a path ([`Room`]'s disk measure).
pub(crate) type FreeKb = dyn Fn(&Path) -> Option<u64> + Send + Sync;
/// Available MiB of memory ([`Room`]'s memory measure).
pub(crate) type AvailableMb = dyn Fn() -> Option<u64> + Send + Sync;
/// The test database's probe by URL ([`Room`]'s database measure).
pub(crate) type DatabaseProbe =
    dyn Fn(&str) -> Result<(), spawn_postgres::ProbeFailure> + Send + Sync;

/// What the integrator measures before it starts a gate, and against what
/// (objective 018). At the start of each judging, after the candidate is
/// built and before the gate starts, [`Room::check`] measures, in this
/// order, stopping at the first that falls short:
///
/// 1. disk: the free KiB (`df`) of the gate's TMPDIR (the `TMPDIR` of the
///    gate's environment, `/tmp` when unset) against
///    SPAWN_GATE_MIN_FREE_GB (default 10), the floor `scripts/disk.sh`
///    reads too: one floor, one meaning;
/// 2. memory: `MemAvailable` in MiB against SPAWN_GATE_MIN_FREE_MEMORY_MB
///    (default 2048), read by the integrator only;
/// 3. database: when SPAWN_TEST_DATABASE_URL is set in the integrator's
///    environment (whatever [`withhold_owners_cluster`](super::env::withhold_owners_cluster) later decides for
///    the gate), a connection within 10 s, then a forced parallel query
///    within 10 s ([`spawn_postgres::parallel_query_probe_with_passfile`]). Any error
///    fails it. Not for a gate whose mission's owner said it needs no test
///    database (`no-test-database`, [`Room::without_test_database`]): that
///    gate never gets the URL, and a test server that is down must not hold
///    back work that never reaches it.
///
/// A threshold of 0 disables its check; one that does not parse is an
/// abort ([`RoomFailure::Bad`]), as a bad floor is to the gate (exit 3). A
/// measure that cannot be read decides nothing: the gate runs, and checks
/// its own floor. The three measures are seams for tests.
#[derive(Clone)]
pub(crate) struct Room {
    /// SPAWN_GATE_MIN_FREE_MEMORY_MB as the integrator's environment sets it.
    min_free_memory_mb: Option<String>,
    /// SPAWN_TEST_DATABASE_URL as the integrator's environment sets it.
    test_database_url: Option<String>,
    /// The gate gets no test database (its mission's `no-test-database`),
    /// so there is none to check.
    no_test_database: bool,
    free_kb: std::sync::Arc<FreeKb>,
    available_mb: std::sync::Arc<AvailableMb>,
    probe: std::sync::Arc<DatabaseProbe>,
}

impl Room {
    /// The checks as the integrator's environment (`lookup`) sets them, on
    /// this host's measures.
    pub(crate) fn from_env(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| lookup(name).filter(|value| !value.is_empty());
        Self {
            min_free_memory_mb: set("SPAWN_GATE_MIN_FREE_MEMORY_MB"),
            test_database_url: set("SPAWN_TEST_DATABASE_URL"),
            no_test_database: false,
            free_kb: std::sync::Arc::new(measured_free_kb),
            available_mb: std::sync::Arc::new(measured_available_mb),
            probe: std::sync::Arc::new(probed_database),
        }
    }

    /// These checks for a gate that gets no test database (its mission's
    /// scenarios hold `no-test-database`): disk and memory only.
    pub(crate) fn without_test_database(&self) -> Self {
        Self {
            test_database_url: None,
            no_test_database: true,
            ..self.clone()
        }
    }

    /// These checks on other measures (tests).
    #[cfg(test)]
    pub(crate) fn measured_by(
        self,
        free_kb: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static,
        available_mb: impl Fn() -> Option<u64> + Send + Sync + 'static,
        probe: impl Fn(&str) -> Result<(), spawn_postgres::ProbeFailure> + Send + Sync + 'static,
    ) -> Self {
        Self {
            free_kb: std::sync::Arc::new(free_kb),
            available_mb: std::sync::Arc::new(available_mb),
            probe: std::sync::Arc::new(probe),
            ..self
        }
    }

    /// Measure the host before a gate whose environment is `env`
    /// ([`gate_env`](super::env::gate_env)): its TMPDIR and SPAWN_GATE_MIN_FREE_GB come from
    /// there. `Ok` with the log of the checks made when the gate may run.
    pub(crate) fn check(&self, env: &[(String, String)]) -> Result<String, RoomFailure> {
        let disk_floor_gb = threshold(
            "SPAWN_GATE_MIN_FREE_GB",
            env_value(env, "SPAWN_GATE_MIN_FREE_GB"),
            DEFAULT_MIN_FREE_GB,
            "GiB",
        )?;
        let memory_floor_mb = threshold(
            "SPAWN_GATE_MIN_FREE_MEMORY_MB",
            self.min_free_memory_mb.as_deref(),
            DEFAULT_MIN_FREE_MEMORY_MB,
            "MiB",
        )?;
        let mut log = String::new();
        let short = |short: Shortfall, mut log: String| {
            let _ = writeln!(log, "{}: the gate did not run", short.line());
            Err(RoomFailure::Short { short, log })
        };
        if disk_floor_gb == 0 {
            log.push_str("disk: SPAWN_GATE_MIN_FREE_GB=0, not checked\n");
        } else {
            let tmpdir = env_value(env, "TMPDIR").unwrap_or("/tmp");
            match (self.free_kb)(Path::new(tmpdir)) {
                None => {
                    let _ = writeln!(
                        log,
                        "disk: the free space of {tmpdir} (TMPDIR) cannot be read; the gate \
                         checks it itself"
                    );
                }
                Some(free_kb) if free_kb < disk_floor_gb.saturating_mul(1_048_576) => {
                    let disk = Shortfall::Disk {
                        free_kb,
                        min_gb: disk_floor_gb,
                        tmpdir: tmpdir.to_string(),
                    };
                    return short(disk, log);
                }
                Some(free_kb) => {
                    let _ = writeln!(
                        log,
                        "disk: {free_kb} KiB free in {tmpdir} (TMPDIR), SPAWN_GATE_MIN_FREE_GB={disk_floor_gb}: ok"
                    );
                }
            }
        }
        if memory_floor_mb == 0 {
            log.push_str("memory: SPAWN_GATE_MIN_FREE_MEMORY_MB=0, not checked\n");
        } else {
            match (self.available_mb)() {
                None => log.push_str("memory: MemAvailable cannot be read; not checked\n"),
                Some(available_mb) if available_mb < memory_floor_mb => {
                    let memory = Shortfall::Memory {
                        available_mb,
                        min_mb: memory_floor_mb,
                    };
                    return short(memory, log);
                }
                Some(available_mb) => {
                    let _ = writeln!(
                        log,
                        "memory: {available_mb} MiB available, SPAWN_GATE_MIN_FREE_MEMORY_MB={memory_floor_mb}: ok"
                    );
                }
            }
        }
        let Some(url) = self.test_database_url.as_deref() else {
            log.push_str(if self.no_test_database {
                "database: this gate gets no test database (no-test-database), nothing to check\n"
            } else {
                "database: SPAWN_TEST_DATABASE_URL is unset, nothing to check\n"
            });
            return Ok(log);
        };
        let server = without_password(&server_of(url), url);
        match (self.probe)(url) {
            Ok(()) => {
                let _ = writeln!(
                    log,
                    "database: the test database ({server}) connected and ran a parallel query: ok"
                );
                Ok(log)
            }
            Err(failure) => {
                let database = Shortfall::Database {
                    server,
                    probe: without_password(&failure.probe, url),
                    error: without_password(&failure.error, url),
                };
                short(database, log)
            }
        }
    }
}

/// A threshold from its text (`None`: unset, the default): whole units, as
/// `scripts/disk.sh` reads SPAWN_GATE_MIN_FREE_GB.
fn threshold(name: &str, text: Option<&str>, default: u64, unit: &str) -> Result<u64, RoomFailure> {
    let Some(text) = text else {
        return Ok(default);
    };
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse::<u64>().ok())
        .flatten()
        .ok_or_else(|| {
            RoomFailure::Bad(format!(
                "{name} is a whole number of {unit}, not '{text}'; the gate did not run"
            ))
        })
}
