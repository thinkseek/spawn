//! SIGHUP Layer-1 config reload for `spawn serve` and its `--ipc` core.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use spawn_host::systemd::{Notice, Notify};

use super::Slots;
use super::stream::{SSE_SLOTS, STREAMS_PER_PEER};

const IMMUTABLE: [&str; 18] = [
    "CREDENTIALS_DIRECTORY",
    "HC_SOCKET",
    "SPAWN_CAS_ROOT",
    "SPAWN_DATABASE_URL",
    "SPAWN_FEATURE_COVERAGE_SNAPSHOT",
    "SPAWN_FEATURE_REGISTRY",
    "SPAWN_FEATURE_ROOT",
    "SPAWN_IPC_SOCK",
    "SPAWN_SERVE_ADDRESS",
    "SPAWN_SERVE_DATABASE_URL",
    "SPAWN_SERVE_EVENTS_POOL",
    "SPAWN_SERVE_LOCAL_OPEN",
    "SPAWN_SERVE_NODE_POOL",
    "SPAWN_SERVE_OPEN_NETWORKS",
    "SPAWN_SERVE_READS_POOL",
    "SPAWN_SERVE_TOKEN",
    "SPAWN_SERVE_WRITES_POOL",
    "SPAWN_WEB_DIR",
];

const MAX_SSE_SLOTS: usize = 4096;
pub(super) const SSE_MAX_SLOTS_ENV: &str = "SPAWN_SSE_MAX_SLOTS";
const SSE_SLOTS_ENV: &str = "SPAWN_SERVE_SSE_SLOTS";

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamLimits {
    pub(super) slots: usize,
    pub(super) per_peer: usize,
}

impl StreamLimits {
    pub(super) fn from_lookup(lookup: Lookup<'_>) -> Result<Self, String> {
        let slots = slots_from_lookup(lookup)?;
        let per_peer = whole(
            lookup,
            "SPAWN_SERVE_STREAMS_PER_PEER",
            STREAMS_PER_PEER.min(slots),
            slots,
        )?;
        Ok(Self { slots, per_peer })
    }

    fn changed(self, next: Self) -> Vec<&'static str> {
        [
            ("SPAWN_SERVE_SSE_SLOTS", self.slots != next.slots),
            (
                "SPAWN_SERVE_STREAMS_PER_PEER",
                self.per_peer != next.per_peer,
            ),
        ]
        .into_iter()
        .filter_map(|(key, changed)| changed.then_some(key))
        .collect()
    }
}

fn slots_from_lookup(lookup: Lookup<'_>) -> Result<usize, String> {
    if let Some(text) = lookup(SSE_MAX_SLOTS_ENV) {
        return bounded_whole(&text, SSE_MAX_SLOTS_ENV, MAX_SSE_SLOTS);
    }
    whole(lookup, SSE_SLOTS_ENV, SSE_SLOTS, MAX_SSE_SLOTS)
}

fn bounded_whole(text: &str, key: &str, max: usize) -> Result<usize, String> {
    text.trim()
        .parse::<usize>()
        .ok()
        .filter(|value| (1..=max).contains(value))
        .ok_or_else(|| format!("{key} must be a whole number from 1 to {max}"))
}

fn whole(lookup: Lookup<'_>, key: &str, default: usize, max: usize) -> Result<usize, String> {
    lookup(key).map_or(Ok(default), |text| bounded_whole(&text, key, max))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Immutable(BTreeMap<&'static str, Option<Vec<u8>>>);

impl Immutable {
    fn from_lookup(lookup: Lookup<'_>) -> Self {
        Self(
            IMMUTABLE
                .iter()
                .map(|&key| {
                    (
                        key,
                        lookup(key).map(|value| Sha256::digest(value.as_bytes()).to_vec()),
                    )
                })
                .collect(),
        )
    }

    fn changed(&self, next: &Self) -> Vec<&'static str> {
        self.0
            .iter()
            .filter(|&(key, digest)| next.0.get(key) != Some(digest))
            .map(|(&key, _)| key)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Reloaded {
        generation: u64,
        keys: Vec<&'static str>,
    },
    Refused {
        keys: Vec<&'static str>,
    },
    Failed {
        reason: String,
    },
}

impl Outcome {
    pub(super) fn line(&self) -> String {
        match self {
            Self::Reloaded { generation, keys } => {
                format!(
                    "config.reloaded generation={generation} keys={}",
                    names(keys)
                )
            }
            Self::Refused { keys } => format!(
                "config.reload_refused keys={} (a restart changes them; the settings in force stay)",
                names(keys)
            ),
            Self::Failed { reason } => {
                format!("config.reload_failed: {reason} (the settings in force stay)")
            }
        }
    }
}

fn names(keys: &[&str]) -> String {
    if keys.is_empty() {
        "none".to_string()
    } else {
        keys.join(",")
    }
}

pub(super) struct Reloader {
    file: Option<PathBuf>,
    immutable: Immutable,
    limits: StreamLimits,
    streams: Option<Arc<Slots>>,
    generation: u64,
}

impl Reloader {
    pub(super) fn new(
        file: Option<PathBuf>,
        environment: Lookup<'_>,
        limits: StreamLimits,
        streams: Option<Arc<Slots>>,
    ) -> Self {
        let set = |key: &str| environment(key).filter(|value| !value.is_empty());
        Self {
            file,
            immutable: Immutable::from_lookup(&set),
            limits,
            streams,
            generation: 0,
        }
    }

    pub(super) fn reload(&mut self, environment: Lookup<'_>) -> Outcome {
        let values = match self.read() {
            Ok(values) => values,
            Err(reason) => return Outcome::Failed { reason },
        };
        let lookup = |key: &str| {
            values
                .get(key)
                .cloned()
                .or_else(|| environment(key))
                .filter(|value| !value.is_empty())
        };
        let refused = self.immutable.changed(&Immutable::from_lookup(&lookup));
        if !refused.is_empty() {
            return Outcome::Refused { keys: refused };
        }
        let next = match StreamLimits::from_lookup(&lookup) {
            Ok(next) => next,
            Err(reason) => return Outcome::Failed { reason },
        };
        let keys = match &self.streams {
            Some(streams) => {
                streams.set_limits(next);
                self.limits.changed(next)
            }
            None => Vec::new(),
        };
        self.limits = next;
        self.generation += 1;
        Outcome::Reloaded {
            generation: self.generation,
            keys,
        }
    }

    pub(super) fn hangup(&mut self, who: &str, notify: &Notify, environment: Lookup<'_>) {
        notify.tell(Notice::Reloading);
        let line = self.reload(environment).line();
        eprintln!("{who}: {line}");
        notify.tell(Notice::Ready(&line));
    }

    fn read(&self) -> Result<BTreeMap<String, String>, String> {
        let Some(path) = &self.file else {
            return Err("SPAWN_RELOAD_FILE is not set: there is no file to read again".to_string());
        };
        spawn_host::env_file::read(path).map_err(|rule| format!("SPAWN_RELOAD_FILE {rule}"))
    }
}

#[cfg(test)]
mod tests;
