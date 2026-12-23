//! Gate environment, Postgres URL parsing, CPU/load policy, and pre-flight host room checks.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(crate) use super::decision::RoomFailure;
use super::decision::Shortfall;

pub(crate) const GATE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "SPAWN_TEST_DATABASE_URL",
    "SPAWN_GATE_MIN_FREE_GB",
    "SPAWN_GATE_JOBS",
    "SPAWN_GATE_HOST_JOBS",
    "SPAWN_GATE_BUILD_JOBS",
    "SPAWN_GATE_PG_IMAGE",
    "SPAWN_GATE_PG_BIN",
    "SPAWN_GATE_BIN",
    "SUPPLY_PA_DEPS",
];
pub(crate) const GATE_ENV_FILE: &str = "SPAWN_GATE_ENV_FILE";
pub(super) const DEFAULT_MIN_FREE_GB: u64 = 10;
const DEFAULT_MIN_FREE_MEMORY_MB: u64 = 2048;
const DATABASE_PROBE_LIMIT: Duration = Duration::from_secs(10);
const MAX_DEFAULT_JOBS: usize = 8;

/// Bounded slice a dedicated TMPDIR loses to wrapper/bwrap setup before the
/// gate's own scratch exists. Fleet measurements show ~15 MiB used on a 4 GiB
/// floor-sized tmpfs; 64 MiB covers setup noise without excusing a real shortage.
pub(super) const TMPDIR_SETUP_HEADROOM_KB: u64 = 64 * 1024;

/// Free and total capacity of a filesystem, both in KiB. `total_kb` is `None`
/// when only the free reading is available (legacy probe / injection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiskSpaceKb {
    pub(crate) free_kb: u64,
    pub(crate) total_kb: Option<u64>,
}

/// Volume-aware disk-room decision. Returns `true` when the gate must short.
///
/// The floor is the free space the gate needs. When the free reading already
/// meets it, there is no shortfall. Otherwise a shortfall is forgiven only
/// when the TMPDIR was provisioned at least at the floor (a dedicated
/// floor-sized/near-floor tmpfs) and the deficit is no larger than the small
/// setup headroom the sandbox wrapper consumes deterministically. Without a
/// total reading the check stays strictly `free < floor`.
pub(crate) fn disk_room_short(free_kb: u64, total_kb: Option<u64>, min_gb: u64) -> bool {
    let required_kb = min_gb.saturating_mul(1_048_576);
    if free_kb >= required_kb {
        return false;
    }
    let within_setup_headroom = required_kb.saturating_sub(free_kb) <= TMPDIR_SETUP_HEADROOM_KB;
    let floor_sized_with_headroom = matches!(
        total_kb,
        Some(total_kb) if total_kb >= required_kb && within_setup_headroom
    );
    !floor_sized_with_headroom
}

// --- Postgres URL ---

fn split_authority_host_port(authority: &str) -> (&str, Option<&str>) {
    match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && (!host.starts_with('[') || host.ends_with(']')) =>
        {
            (host, Some(port))
        }
        _ => (authority, None),
    }
}

fn percent_decoded(text: &str) -> String {
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::with_capacity(text.len()), 0);
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'?'));
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn server_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let param = |name: &str| {
        query
            .split('&')
            .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
            .map(percent_decoded)
    };
    let (raw_host, raw_port) = split_authority_host_port(authority);
    let host = match percent_decoded(raw_host) {
        h if h.is_empty() => param("host").unwrap_or_default(),
        h => h,
    };
    let port = raw_port
        .map(str::to_string)
        .or_else(|| param("port"))
        .unwrap_or_else(|| "5432".to_string());
    let db = if path.is_empty() {
        param("dbname").unwrap_or_default()
    } else {
        percent_decoded(path)
    };
    format!("{host}:{port}/{db}")
}

pub(crate) fn without_password(text: &str, url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = rest.split('/').next().unwrap_or(rest);
    let mut secrets = Vec::new();
    if let Some((login, _)) = authority.rsplit_once('@')
        && let Some((_, pw)) = login.split_once(':')
    {
        secrets.push(pw.to_string());
    }
    for pair in query.split('&') {
        if let Some(pw) = pair.strip_prefix("password=") {
            secrets.push(pw.to_string());
        }
    }
    let decoded: Vec<String> = secrets.iter().map(|s| percent_decoded(s)).collect();
    secrets.extend(decoded);
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut out = text.to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(secret.as_str(), "***");
    }
    out
}

fn cluster_of(url: &str) -> (String, String) {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = split_authority_host_port(authority);
    let host = host.replace("%2F", "/").replace("%2f", "/");
    let norm = match host.trim_start_matches('[').trim_end_matches(']') {
        "localhost" | "::1" | "127.0.0.1" => "127.0.0.1".to_string(),
        _ => host.trim_end_matches('/').to_string(),
    };
    (norm, port.unwrap_or("5432").to_string())
}

// --- Gate Env ---

pub(crate) fn gate_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let owner = lookup("SPAWN_DATABASE_URL");
    GATE_ENV
        .iter()
        .filter_map(|&name| {
            lookup(name)
                .filter(|v| !v.is_empty())
                .map(|v| (name.to_string(), v))
        })
        .filter(|(name, value)| {
            name != "SPAWN_TEST_DATABASE_URL"
                || owner
                    .as_deref()
                    .is_none_or(|o| cluster_of(o) != cluster_of(value))
        })
        .collect()
}

pub(crate) fn write_gate_env(
    path: &Path,
    pid: u32,
    env: &[(String, String)],
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut records = format!("SPAWN_INTEGRATE_PID={pid}\0").into_bytes();
    for (k, v) in env {
        records.extend_from_slice(format!("{k}={v}\0").as_bytes());
    }
    let staged = path.with_file_name(format!(
        ".{}.{pid}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("gate-env")
    ));
    let _ = std::fs::remove_file(&staged);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let written = file.write_all(&records).and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| std::fs::rename(&staged, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&staged);
        })
}

pub(crate) fn withhold_owners_cluster(
    env: &[(String, String)],
    owner: Option<&str>,
    identity: impl Fn(&str) -> Result<String, String>,
) -> (Vec<(String, String)>, Option<String>) {
    let Some((_, test)) = env.iter().find(|(k, _)| k == "SPAWN_TEST_DATABASE_URL") else {
        return (env.to_vec(), None);
    };
    let reason = match owner {
        None => Some(
            "SPAWN_DATABASE_URL is unset, so the test server cannot be told apart from the owner's"
                .to_string(),
        ),
        Some(owner) => match (identity(owner), identity(test)) {
            (Ok(o), Ok(t)) if o != t => None,
            (Ok(_), Ok(_)) => {
                Some("SPAWN_TEST_DATABASE_URL reaches the owner's server".to_string())
            }
            (Err(e), _) => Some(format!("the owner's server has no readable identity: {e}")),
            (_, Err(e)) => Some(format!("the test server has no readable identity: {e}")),
        },
    };
    match reason {
        None => (env.to_vec(), None),
        Some(r) => (
            env.iter()
                .filter(|(k, _)| k != "SPAWN_TEST_DATABASE_URL")
                .cloned()
                .collect(),
            Some(format!(
                "{r}; the gate does not get SPAWN_TEST_DATABASE_URL"
            )),
        ),
    }
}

pub(super) fn env_value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

// --- CPU & Load Policy ---

pub(super) fn whole(text: &str) -> Option<usize> {
    let t = text.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) || (t.len() > 1 && t.starts_with('0'))
    {
        return None;
    }
    t.parse().ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cpu {
    pub(crate) cores: usize,
    pub(crate) reserved: usize,
    pub(crate) jobs: Option<usize>,
}

impl Cpu {
    pub(crate) fn from_env(
        lookup: impl Fn(&str) -> Option<String>,
        cores: usize,
    ) -> Result<Self, String> {
        let cores = cores.max(1);
        let set = |n: &str| lookup(n).filter(|v| !v.trim().is_empty());
        let jobs =
            match set("SPAWN_GATE_JOBS") {
                None => None,
                Some(t) => Some(whole(&t).filter(|&j| j >= 1).ok_or_else(|| {
                    format!("SPAWN_GATE_JOBS is a whole number from 1, not '{t}'")
                })?),
            };
        let reserved = match set("SPAWN_GATE_WORKER_CORES") {
            None => (cores / 4).max(1).min(cores - 1),
            Some(t) => whole(&t).filter(|&k| k < cores).ok_or_else(|| {
                format!(
                    "SPAWN_GATE_WORKER_CORES is a whole number from 0 to {}, not '{t}'",
                    cores - 1
                )
            })?,
        };
        Ok(Self {
            cores,
            reserved,
            jobs,
        })
    }

    pub(crate) fn jobs_for(&self, shared: bool, at_once: usize) -> usize {
        if let Some(j) = self.jobs {
            return j;
        }
        if shared {
            return 1;
        }
        ((self.cores - self.reserved) / at_once.max(1)).clamp(1, MAX_DEFAULT_JOBS)
    }

    pub(crate) fn fits(&self, running: usize, jobs: usize) -> bool {
        running == 0 || running + jobs + self.reserved <= self.cores
    }

    pub(crate) fn jobs_under_load(
        &self,
        shared: bool,
        at_once: usize,
        load_1m: f64,
        ceiling: f64,
    ) -> usize {
        let base = self.jobs_for(shared, at_once);
        if !load_1m.is_finite() || load_1m < 0.0 || !ceiling.is_finite() || ceiling <= 0.0 {
            return base;
        }
        if load_1m >= ceiling {
            1
        } else if load_1m >= ceiling * 0.75 {
            (base / 2).max(1)
        } else {
            base
        }
    }
}

pub(crate) fn parse_loadavg(text: &str) -> Option<(f64, f64, f64)> {
    let mut parts = text.split_whitespace();
    let num = |raw: Option<&str>| {
        raw?.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    Some((num(parts.next())?, num(parts.next())?, num(parts.next())?))
}

pub(super) fn measured_load_1m() -> Option<f64> {
    parse_loadavg(&std::fs::read_to_string("/proc/loadavg").ok()?).map(|(one, ..)| one)
}

pub(super) fn host_cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

pub(crate) fn parse_online_cpus(text: &str) -> Option<usize> {
    let mut total = 0_usize;
    for entry in text.split(',') {
        let e = entry.trim();
        if e.is_empty() {
            return None;
        }
        if let Some((a, b)) = e.split_once('-') {
            let (s, end) = (
                a.trim().parse::<usize>().ok()?,
                b.trim().parse::<usize>().ok()?,
            );
            if end < s {
                return None;
            }
            total = total.checked_add(end - s + 1)?;
        } else {
            e.parse::<usize>().ok()?;
            total = total.checked_add(1)?;
        }
    }
    (total > 0).then_some(total)
}

pub(super) fn load_domain_cores() -> usize {
    if let Ok(text) = std::fs::read_to_string("/sys/devices/system/cpu/online")
        && let Some(n) = parse_online_cpus(&text)
    {
        return n;
    }
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .map(|t| t.lines().filter(|l| l.starts_with("processor")).count())
        .filter(|&n| n > 0)
        .unwrap_or_else(host_cores)
}

pub(crate) fn on_shared_server(env: &[(String, String)]) -> bool {
    let set = |n: &str| env_value(env, n).is_some_and(|v| !v.is_empty());
    set("SPAWN_TEST_DATABASE_URL") && !set("SPAWN_GATE_PG_IMAGE") && !set("SPAWN_GATE_PG_BIN")
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LoadPolicy {
    pub(super) max_load: Option<f64>,
    pub(super) backoff_ms: u64,
    pub(super) max_backoff_attempts: usize,
    pub(super) max_load_retries: usize,
}

impl LoadPolicy {
    pub(super) fn from_env(lookup: impl Fn(&str) -> Option<String>, load_cores: usize) -> Self {
        let set = |n: &str| lookup(n).filter(|v| !v.trim().is_empty());
        let f64_env = |n: &str| {
            set(n).and_then(|r| {
                r.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
            })
        };
        let max_load = if let Some(abs) = f64_env("SPAWN_GATE_MAX_LOAD") {
            (abs > 0.0).then_some(abs)
        } else {
            let ratio = f64_env("SPAWN_GATE_MAX_LOAD_PER_CORE").unwrap_or(2.0);
            (ratio > 0.0)
                .then(|| ratio * f64::from(u32::try_from(load_cores.max(1)).unwrap_or(u32::MAX)))
        };
        Self {
            max_load,
            backoff_ms: set("SPAWN_GATE_LOAD_BACKOFF_MS")
                .and_then(|r| r.trim().parse::<u64>().ok())
                .unwrap_or(2_000)
                .min(30_000),
            max_backoff_attempts: set("SPAWN_GATE_LOAD_BACKOFF_ATTEMPTS")
                .and_then(|r| whole(&r))
                .unwrap_or(3)
                .min(5),
            max_load_retries: set("SPAWN_GATE_LOAD_RETRIES")
                .and_then(|r| whole(&r))
                .unwrap_or(1)
                .min(3),
        }
    }

    pub(super) fn is_high(&self, load_1m: Option<f64>) -> bool {
        matches!((self.max_load, load_1m), (Some(lim), Some(cur)) if cur.is_finite() && cur >= lim)
    }
}

pub(crate) struct GateRequest<'a> {
    pub(crate) gate: &'a Path,
    pub(crate) repo: &'a Path,
    pub(crate) base: &'a str,
    pub(crate) candidate: &'a str,
    pub(crate) scenarios: &'a Path,
    pub(crate) scenario: Option<&'a Path>,
}

pub(super) struct GateHost<'a> {
    pub(super) parent: &'a Path,
    pub(super) disk_space: &'a dyn Fn(&Path) -> Option<DiskSpaceKb>,
    pub(super) load_1m: &'a dyn Fn() -> Option<f64>,
    pub(super) sleep: &'a dyn Fn(Duration),
    pub(super) policy: LoadPolicy,
}

// --- Room Pre-Flight Checks ---

pub(super) fn measured_disk_space(path: &Path) -> Option<DiskSpaceKb> {
    let space = crate::disk::space(path).ok()?;
    Some(DiskSpaceKb {
        free_kb: space.free / 1024,
        total_kb: Some(space.total / 1024),
    })
}

pub(super) fn available_mb(meminfo: &str) -> Option<u64> {
    let mut words = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .split_whitespace();
    let kib: u64 = words.next()?.parse().ok()?;
    matches!(words.next(), None | Some("kB")).then_some(kib / 1024)
}

fn measured_available_mb() -> Option<u64> {
    available_mb(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn probed_database(url: &str) -> Result<(), spawn_postgres::ProbeFailure> {
    spawn_postgres::parallel_query_probe_with_passfile(
        url,
        DATABASE_PROBE_LIMIT,
        crate::config::pg_passfile().as_deref(),
    )
}

pub(crate) type DiskSpaceProbe = dyn Fn(&Path) -> Option<DiskSpaceKb> + Send + Sync;
pub(crate) type AvailableMb = dyn Fn() -> Option<u64> + Send + Sync;
pub(crate) type DatabaseProbe =
    dyn Fn(&str) -> Result<(), spawn_postgres::ProbeFailure> + Send + Sync;

#[derive(Clone)]
pub(crate) struct Room {
    min_free_memory_mb: Option<String>,
    test_database_url: Option<String>,
    no_test_database: bool,
    disk_space: Arc<DiskSpaceProbe>,
    available_mb: Arc<AvailableMb>,
    probe: Arc<DatabaseProbe>,
}

impl Room {
    pub(crate) fn from_env(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let set = |n: &str| lookup(n).filter(|v| !v.is_empty());
        Self {
            min_free_memory_mb: set("SPAWN_GATE_MIN_FREE_MEMORY_MB"),
            test_database_url: set("SPAWN_TEST_DATABASE_URL"),
            no_test_database: false,
            disk_space: Arc::new(measured_disk_space),
            available_mb: Arc::new(measured_available_mb),
            probe: Arc::new(probed_database),
        }
    }

    pub(crate) fn without_test_database(&self) -> Self {
        Self {
            test_database_url: None,
            no_test_database: true,
            ..self.clone()
        }
    }

    #[cfg(test)]
    pub(crate) fn measured_by(
        self,
        free_kb: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static,
        available_mb: impl Fn() -> Option<u64> + Send + Sync + 'static,
        probe: impl Fn(&str) -> Result<(), spawn_postgres::ProbeFailure> + Send + Sync + 'static,
    ) -> Self {
        self.measured_space_by(
            move |path| {
                free_kb(path).map(|free_kb| DiskSpaceKb {
                    free_kb,
                    total_kb: None,
                })
            },
            available_mb,
            probe,
        )
    }

    #[cfg(test)]
    pub(crate) fn measured_space_by(
        self,
        disk_space: impl Fn(&Path) -> Option<DiskSpaceKb> + Send + Sync + 'static,
        available_mb: impl Fn() -> Option<u64> + Send + Sync + 'static,
        probe: impl Fn(&str) -> Result<(), spawn_postgres::ProbeFailure> + Send + Sync + 'static,
    ) -> Self {
        Self {
            disk_space: Arc::new(disk_space),
            available_mb: Arc::new(available_mb),
            probe: Arc::new(probe),
            ..self
        }
    }

    fn parse_floor(
        name: &str,
        text: Option<&str>,
        def: u64,
        unit: &str,
    ) -> Result<u64, RoomFailure> {
        let Some(t) = text else {
            return Ok(def);
        };
        t.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| t.parse::<u64>().ok())
            .flatten()
            .ok_or_else(|| {
                RoomFailure::Bad(format!(
                    "{name} is a whole number of {unit}, not '{t}'; the gate did not run"
                ))
            })
    }

    fn short(s: Shortfall, mut log: String) -> Result<String, RoomFailure> {
        let _ = writeln!(log, "{}: the gate did not run", s.line());
        Err(RoomFailure::Short { short: s, log })
    }

    pub(crate) fn check(&self, env: &[(String, String)]) -> Result<String, RoomFailure> {
        let disk_gb = Self::parse_floor(
            "SPAWN_GATE_MIN_FREE_GB",
            env_value(env, "SPAWN_GATE_MIN_FREE_GB"),
            DEFAULT_MIN_FREE_GB,
            "GiB",
        )?;
        let mem_mb = Self::parse_floor(
            "SPAWN_GATE_MIN_FREE_MEMORY_MB",
            self.min_free_memory_mb.as_deref(),
            DEFAULT_MIN_FREE_MEMORY_MB,
            "MiB",
        )?;
        let mut log = String::new();
        if disk_gb == 0 {
            log.push_str("disk: SPAWN_GATE_MIN_FREE_GB=0, not checked\n");
        } else {
            let tmpdir = env_value(env, "TMPDIR").unwrap_or("/tmp");
            match (self.disk_space)(Path::new(tmpdir)) {
                None => {
                    let _ = writeln!(
                        log,
                        "disk: the free space of {tmpdir} (TMPDIR) cannot be read; the gate checks it itself"
                    );
                }
                Some(space) if disk_room_short(space.free_kb, space.total_kb, disk_gb) => {
                    return Self::short(
                        Shortfall::Disk {
                            free_kb: space.free_kb,
                            min_gb: disk_gb,
                            tmpdir: tmpdir.to_string(),
                        },
                        log,
                    );
                }
                Some(space) => {
                    let _ = writeln!(
                        log,
                        "disk: {} KiB free in {tmpdir} (TMPDIR), SPAWN_GATE_MIN_FREE_GB={disk_gb}: ok",
                        space.free_kb
                    );
                }
            }
        }
        if mem_mb == 0 {
            log.push_str("memory: SPAWN_GATE_MIN_FREE_MEMORY_MB=0, not checked\n");
        } else {
            match (self.available_mb)() {
                None => log.push_str("memory: MemAvailable cannot be read; not checked\n"),
                Some(available_mb) if available_mb < mem_mb => {
                    return Self::short(
                        Shortfall::Memory {
                            available_mb,
                            min_mb: mem_mb,
                        },
                        log,
                    );
                }
                Some(available_mb) => {
                    let _ = writeln!(
                        log,
                        "memory: {available_mb} MiB available, SPAWN_GATE_MIN_FREE_MEMORY_MB={mem_mb}: ok"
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
            Err(f) => Self::short(
                Shortfall::Database {
                    server,
                    probe: without_password(&f.probe, url),
                    error: without_password(&f.error, url),
                },
                log,
            ),
        }
    }
}
