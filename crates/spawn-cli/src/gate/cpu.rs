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
    /// while preserving at least one slot.
    pub(crate) fn jobs_under_load(
        &self,
        shared: bool,
        at_once: usize,
        load_1m: f64,
        max_load_per_core: f64,
    ) -> usize {
        let base = self.jobs_for(shared, at_once);
        if !load_1m.is_finite()
            || load_1m < 0.0
            || !max_load_per_core.is_finite()
            || max_load_per_core <= 0.0
        {
            return base;
        }
        let cores_f64 = f64::from(u32::try_from(self.cores.max(1)).unwrap_or(u32::MAX));
        let ceiling = max_load_per_core * cores_f64;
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

pub(super) fn host_cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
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
