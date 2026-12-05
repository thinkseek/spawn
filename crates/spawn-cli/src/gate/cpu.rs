//! The host's cores and load: how many scenarios each gate runs at once
//! ([`Cpu`]).

use super::env::env_value;

/// The most scenarios a gate runs at once by default, as gate.sh caps its
/// own default.
const MAX_DEFAULT_JOBS: usize = 8;

/// The host's cores and how the integrator shares them among its gates
/// (gate-cpu-room). Each gate gets SPAWN_GATE_JOBS from the integrator
/// ([`Cpu::jobs_for`]), never its own default: the owner's
/// SPAWN_GATE_JOBS when set; 1 for a gate on the shared test server
/// (whose connections every agent's tests share, as gate.sh says); else
/// the cores less those kept for the workers, divided among the gates that
/// can run at once, at most 8. That number is also the host's whole
/// scenario budget ([`GATE_ENV`](super::env::GATE_ENV)'s SPAWN_GATE_HOST_JOBS, which gate.sh
/// takes by default): every scenario run on the host, from every gate,
/// holds one of them, so several gates share it instead of each running
/// its own (2026-11-08: two gates' heavy scenarios at once starved a test
/// past its wait and a task was rejected wrongly). A gate starts only when its jobs, the
/// running gates' jobs and the cores kept for the workers fit within the
/// cores, or when no gate runs ([`Cpu::fits`]); otherwise it waits for the
/// next pass, as it waits for a gate slot: no record, no count. (2026-11-08:
/// with SPAWN_GATE_PG_BIN each gate took half of the 9 cores, two or three
/// gates and the workers made a load of 18-20, and a gate failed on its
/// base.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cpu {
    /// The host's cores (`available_parallelism`).
    pub(crate) cores: usize,
    /// Cores kept for the workers and the host: SPAWN_GATE_WORKER_CORES,
    /// a whole number from 0 to `cores` - 1, by default a quarter of the
    /// cores (at least 1).
    pub(crate) reserved: usize,
    /// SPAWN_GATE_JOBS as the owner set it: every gate runs that many.
    pub(crate) jobs: Option<usize>,
}

impl Cpu {
    /// The settings as the integrator's environment (`lookup`) sets them,
    /// for a host of `cores` cores. A setting that does not parse is an
    /// error: the integrator does not start, as for `--gates`.
    pub(crate) fn from_env(
        lookup: impl Fn(&str) -> Option<String>,
        cores: usize,
    ) -> Result<Self, String> {
        let cores = cores.max(1);
        let set = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let jobs = match set("SPAWN_GATE_JOBS") {
            None => None,
            Some(text) => Some(whole(&text).filter(|jobs| *jobs >= 1).ok_or_else(|| {
                format!("SPAWN_GATE_JOBS is a whole number from 1, not '{text}'")
            })?),
        };
        let reserved = match set("SPAWN_GATE_WORKER_CORES") {
            None => (cores / 4).max(1).min(cores - 1),
            Some(text) => whole(&text).filter(|kept| *kept < cores).ok_or_else(|| {
                format!(
                    "SPAWN_GATE_WORKER_CORES is a whole number from 0 to {}, not '{text}'",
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

    /// The jobs of a gate when `at_once` gates can run at once; `shared`:
    /// the gate runs on the shared test server (it gets
    /// SPAWN_TEST_DATABASE_URL and no server of its own).
    pub(crate) fn jobs_for(&self, shared: bool, at_once: usize) -> usize {
        if let Some(jobs) = self.jobs {
            return jobs;
        }
        if shared {
            return 1;
        }
        ((self.cores - self.reserved) / at_once.max(1)).clamp(1, MAX_DEFAULT_JOBS)
    }

    /// Whether a gate of `jobs` may start beside running gates of
    /// `running` jobs in all: they and the cores kept for the workers fit
    /// within the cores, or no gate runs (one gate always may: a host whose
    /// cores cannot hold even one must still judge).
    pub(crate) fn fits(&self, running: usize, jobs: usize) -> bool {
        running == 0 || running + jobs + self.reserved <= self.cores
    }

    /// Scale gate concurrency down under elevated host 1-minute load (#28)
    /// while preserving at least one slot. `ceiling` is the high-load
    /// threshold expressed in the SAME scope as `load_1m`: the system-wide
    /// `/proc/loadavg` domain, whose core count is [`load_domain_cores`]
    /// (LOAD-SCOPE-01). The job base still comes from this gate's own CPU
    /// budget ([`Cpu::cores`], affinity-aware); only the load tiers use the
    /// absolute ceiling.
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

/// Parse `(1m, 5m, 15m)` load averages from `/proc/loadavg` text.
pub(crate) fn parse_loadavg(text: &str) -> Option<(f64, f64, f64)> {
    let mut parts = text.split_whitespace();
    let parse = |raw: Option<&str>| {
        raw?.parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    Some((
        parse(parts.next())?,
        parse(parts.next())?,
        parse(parts.next())?,
    ))
}

pub(super) fn measured_load_1m() -> Option<f64> {
    parse_loadavg(&std::fs::read_to_string("/proc/loadavg").ok()?).map(|(one, _, _)| one)
}

/// The cores this process is allowed to run on: `sched_getaffinity`, which
/// shrinks under `taskset`/cpuset. This is the right width for the gate's
/// own scenario budget ([`Cpu`]); it is NOT the scope of `/proc/loadavg`.
pub(super) fn host_cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// The core count of the load-average domain [`measured_load_1m`] reads:
/// the machine's online CPUs, not this process's affinity mask.
///
/// `/proc/loadavg` is the kernel's system-wide runnable/uninterruptible
/// average over every online CPU; it is neither cpuset- nor cgroup-scoped.
/// The load guard's threshold (`SPAWN_GATE_MAX_LOAD_PER_CORE` times the core
/// count) must therefore scale by this count. Using [`host_cores`] here
/// made a `taskset -c 0-8` gate on a 192-core shared host compare a
/// 192-core load (observed 254) against a 9-core threshold (18): the guard
/// was permanently "high", every rejected candidate was silently run a
/// second time and the failure resolved as a non-verdict `host_fault`
/// (LOAD-SCOPE-01, R4 shard adjudication 2026-12-04). On a dedicated host
/// the two counts are equal, so behavior there is unchanged.
pub(super) fn load_domain_cores() -> usize {
    online_cpu_count().unwrap_or_else(host_cores)
}

/// Parse the Linux `cpulist` grammar of `/sys/devices/system/cpu/online`
/// (`"0-8,10"` → 10 online CPUs). Every entry is a single CPU index or an
/// inclusive `A-B` range; an empty or malformed list yields `None` so the
/// caller falls back rather than building a wrong threshold.
pub(crate) fn parse_online_cpus(text: &str) -> Option<usize> {
    let mut total = 0_usize;
    for entry in text.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            return None;
        }
        if let Some((start, end)) = entry.split_once('-') {
            let start = start.trim().parse::<usize>().ok()?;
            let end = end.trim().parse::<usize>().ok()?;
            if end < start {
                return None;
            }
            total = total.checked_add(end - start + 1)?;
        } else {
            entry.parse::<usize>().ok()?;
            total = total.checked_add(1)?;
        }
    }
    (total > 0).then_some(total)
}

fn online_cpu_count() -> Option<usize> {
    if let Ok(text) = std::fs::read_to_string("/sys/devices/system/cpu/online")
        && let Some(count) = parse_online_cpus(&text)
    {
        return Some(count);
    }
    // Fallback for environments without the sysfs online file: count the
    // processor lines in /proc/cpuinfo (one per online logical CPU).
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    let count = cpuinfo
        .lines()
        .filter(|line| line.starts_with("processor"))
        .count();
    (count > 0).then_some(count)
}

/// A whole number as gate.sh reads one: digits only, no sign, no leading
/// zero (0 itself is a whole number).
pub(super) fn whole(text: &str) -> Option<usize> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse().ok()
}

/// Whether a gate whose environment is `env` runs on the shared test
/// server: it gets SPAWN_TEST_DATABASE_URL and neither SPAWN_GATE_PG_IMAGE
/// nor SPAWN_GATE_PG_BIN (gate.sh then defaults to one job).
pub(crate) fn on_shared_server(env: &[(String, String)]) -> bool {
    let set = |name: &str| env_value(env, name).is_some_and(|value| !value.is_empty());
    set("SPAWN_TEST_DATABASE_URL") && !set("SPAWN_GATE_PG_IMAGE") && !set("SPAWN_GATE_PG_BIN")
}
