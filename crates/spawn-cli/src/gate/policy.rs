//! The host-load guard's settings (#28), and the request and the host one
//! judging runs with.

use super::cpu::whole;
use std::path::Path;
use std::time::Duration;

const DEFAULT_MAX_LOAD_PER_CORE: f64 = 2.0;
const DEFAULT_LOAD_BACKOFF_MS: u64 = 2_000;
const MAX_LOAD_BACKOFF_MS: u64 = 30_000;
const DEFAULT_LOAD_BACKOFF_ATTEMPTS: usize = 3;
const MAX_LOAD_BACKOFF_ATTEMPTS: usize = 5;
const DEFAULT_LOAD_RETRIES: usize = 1;
const MAX_LOAD_RETRIES: usize = 3;

/// Host-load guard configuration (#28), read outside the gate sandbox.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LoadPolicy {
    pub(super) max_load: Option<f64>,
    pub(super) backoff_ms: u64,
    pub(super) max_backoff_attempts: usize,
    pub(super) max_load_retries: usize,
}

impl LoadPolicy {
    /// Build the guard from the gate environment. `load_cores` is the core
    /// count of the load sample's own scope: the system-wide
    /// `/proc/loadavg` is averaged over the machine's online CPUs, so the
    /// default threshold is `SPAWN_GATE_MAX_LOAD_PER_CORE * load_cores`
    /// with [`super::cpu::load_domain_cores`] (never the process's
    /// affinity count — LOAD-SCOPE-01). An explicit
    /// `SPAWN_GATE_MAX_LOAD` absolute value overrides the ratio entirely.
    pub(super) fn from_env(lookup: impl Fn(&str) -> Option<String>, load_cores: usize) -> Self {
        let set = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let non_neg_f64 = |name: &str| {
            set(name).and_then(|raw| {
                raw.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && *value >= 0.0)
            })
        };
        let max_load = if let Some(abs) = non_neg_f64("SPAWN_GATE_MAX_LOAD") {
            (abs > 0.0).then_some(abs)
        } else {
            let ratio =
                non_neg_f64("SPAWN_GATE_MAX_LOAD_PER_CORE").unwrap_or(DEFAULT_MAX_LOAD_PER_CORE);
            if ratio > 0.0 {
                let cores_f64 = f64::from(u32::try_from(load_cores.max(1)).unwrap_or(u32::MAX));
                Some(ratio * cores_f64)
            } else {
                None
            }
        };
        let backoff_ms = set("SPAWN_GATE_LOAD_BACKOFF_MS")
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_LOAD_BACKOFF_MS)
            .min(MAX_LOAD_BACKOFF_MS);
        let max_backoff_attempts = set("SPAWN_GATE_LOAD_BACKOFF_ATTEMPTS")
            .and_then(|raw| whole(&raw))
            .unwrap_or(DEFAULT_LOAD_BACKOFF_ATTEMPTS)
            .min(MAX_LOAD_BACKOFF_ATTEMPTS);
        let max_load_retries = set("SPAWN_GATE_LOAD_RETRIES")
            .and_then(|raw| whole(&raw))
            .unwrap_or(DEFAULT_LOAD_RETRIES)
            .min(MAX_LOAD_RETRIES);
        Self {
            max_load,
            backoff_ms,
            max_backoff_attempts,
            max_load_retries,
        }
    }

    pub(super) fn is_high(&self, load_1m: Option<f64>) -> bool {
        match (self.max_load, load_1m) {
            (Some(limit), Some(current)) => current.is_finite() && current >= limit,
            _ => false,
        }
    }
}

pub(super) struct GateRequest<'a> {
    pub(super) gate: &'a Path,
    pub(super) repo: &'a Path,
    pub(super) base: &'a str,
    pub(super) candidate: &'a str,
    pub(super) scenarios: &'a Path,
    pub(super) scenario: Option<&'a Path>,
}

pub(super) struct GateHost<'a> {
    pub(super) parent: &'a Path,
    pub(super) free_kb: &'a dyn Fn(&Path) -> Option<u64>,
    pub(super) load_1m: &'a dyn Fn() -> Option<f64>,
    pub(super) sleep: &'a dyn Fn(Duration),
    pub(super) policy: LoadPolicy,
}
