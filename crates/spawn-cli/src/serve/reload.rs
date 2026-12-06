//! Layer-1 reload for `spawn serve` and its `--ipc` core: on SIGHUP
//! (`ExecReload=`) the unit's environment file (`SPAWN_RELOAD_FILE`, the
//! file its `EnvironmentFile=` names) is read again, its values over this
//! process's environment, and the reload is all or nothing.
//!
//! - What a reload changes, at once: the stream slots,
//!   `SPAWN_SERVE_SSE_SLOTS` (default [`SSE_SLOTS`], at most
//!   [`MAX_SSE_SLOTS`]) and `SPAWN_SERVE_STREAMS_PER_PEER` (default
//!   [`STREAMS_PER_PEER`], at most the slots). A stream reads them as it
//!   takes a slot; one that holds a slot keeps it. The startup cap is also
//!   accepted under the issue-#552 canonical name [`SSE_MAX_SLOTS_ENV`]
//!   (`SPAWN_SSE_MAX_SLOTS`), read through the config boundary; it takes
//!   precedence over the reload-file alias `SPAWN_SERVE_SSE_SLOTS`, and the
//!   same single resolver serves the start and every reload so a SIGHUP can
//!   never revert a cap the process started with.
//! - What it may not change ([`IMMUTABLE`]): the database URLs, the
//!   address and socket, the token and who reads without it, the pools'
//!   sizes, the web and feature-map files, the health-check socket and the
//!   credentials directory. Each is taken once at start (the pools are
//!   built and the owner URL dropped), so a change to any refuses the whole
//!   reload and a restart applies it. Each is held as a SHA-256 of its
//!   value, never the value: serve keeps no URL or token in memory for
//!   this.
//! - The file is read in [`spawn_host::env_file`]'s narrow grammar: one
//!   with a line systemd could read otherwise (a quoted value over several
//!   lines, a continuation, a backslash) fails the whole reload before any
//!   setting changes, as does a file that cannot be read or a value that
//!   does not parse. The reason names `SPAWN_RELOAD_FILE` and the rule,
//!   never the file's path. Refused or failed, what is in force stays.
//! - Each outcome is one journal line naming keys only, never a value
//!   (`config.reloaded`, `config.reload_refused`, `config.reload_failed`),
//!   and the service manager is told (`RELOADING=1`, then `READY=1`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use spawn_host::systemd::{Notice, Notify};

use super::Slots;
use super::stream::{SSE_SLOTS, STREAMS_PER_PEER};

/// The settings a reload may not change: each is taken once, at start.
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

/// The most stream slots the start or a reload sets.
const MAX_SSE_SLOTS: usize = 4096;

/// Issue #552 canonical startup cap for concurrent `/api/stream` streams.
/// Read only through the config boundary (`crate::config::env_value`); the
/// value is the per-process admission ceiling, and the 65th concurrent stream
/// past it gets the fixed `503 busy` contract.
pub(super) const SSE_MAX_SLOTS_ENV: &str = "SPAWN_SSE_MAX_SLOTS";
/// The SIGHUP-reload file key and the backward-compatible alias for
/// [`SSE_MAX_SLOTS_ENV`]. Kept as the journaled reload key and the name the
/// unit's `EnvironmentFile` has historically used.
const SSE_SLOTS_ENV: &str = "SPAWN_SERVE_SSE_SLOTS";

/// A setting's value by name; `None` for one unset or empty.
type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The stream slots' limits: streams at once, and from one far address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamLimits {
    pub(super) slots: usize,
    pub(super) per_peer: usize,
}

impl StreamLimits {
    /// The limits `lookup` sets, each its default when unset. An error
    /// names the key and its rule, never the value.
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

    /// The keys whose values differ in `next`.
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

/// Resolve the global stream-slot cap: the issue-#552 canonical name
/// [`SSE_MAX_SLOTS_ENV`] wins when set; otherwise the reload alias
/// [`SSE_SLOTS_ENV`]; otherwise the built-in [`SSE_SLOTS`] default. Every set
/// value is validated by [`bounded_whole`], so `0`, negative numbers (the
/// unsigned parse rejects the sign), whitespace-only or absurd values fail the
/// start/reload closed with the key and its rule.
fn slots_from_lookup(lookup: Lookup<'_>) -> Result<usize, String> {
    if let Some(text) = lookup(SSE_MAX_SLOTS_ENV) {
        return bounded_whole(&text, SSE_MAX_SLOTS_ENV, MAX_SSE_SLOTS);
    }
    whole(lookup, SSE_SLOTS_ENV, SSE_SLOTS, MAX_SSE_SLOTS)
}

/// `text` as a whole number in `1..=max`; an error names `key` and the rule,
/// never the supplied value.
fn bounded_whole(text: &str, key: &str, max: usize) -> Result<usize, String> {
    text.trim()
        .parse::<usize>()
        .ok()
        .filter(|value| (1..=max).contains(value))
        .ok_or_else(|| format!("{key} must be a whole number from 1 to {max}"))
}

/// `key`'s whole number from 1 to `max`; `default` when unset.
fn whole(lookup: Lookup<'_>, key: &str, default: usize, max: usize) -> Result<usize, String> {
    let Some(text) = lookup(key) else {
        return Ok(default);
    };
    bounded_whole(&text, key, max)
}

/// The settings a reload may not change, as they were at start: a SHA-256
/// of each one's value (none for one unset), never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Immutable(BTreeMap<&'static str, Option<Vec<u8>>>);

impl Immutable {
    fn from_lookup(lookup: Lookup<'_>) -> Self {
        Self(
            IMMUTABLE
                .iter()
                .map(|&key| {
                    let digest = lookup(key).map(|value| Sha256::digest(value.as_bytes()).to_vec());
                    (key, digest)
                })
                .collect(),
        )
    }

    /// The keys whose values differ in `next`.
    fn changed(&self, next: &Self) -> Vec<&'static str> {
        self.0
            .iter()
            .filter(|&(key, digest)| next.0.get(key) != Some(digest))
            .map(|(&key, _)| key)
            .collect()
    }
}

/// How one reload ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Swapped in: the generation now in force and the keys that changed.
    Reloaded {
        generation: u64,
        keys: Vec<&'static str>,
    },
    /// Settings a restart changes were changed: nothing is swapped.
    Refused { keys: Vec<&'static str> },
    /// The file could not be read, or a value does not parse: nothing is
    /// swapped.
    Failed { reason: String },
}

impl Outcome {
    /// The journal's line: key names only, never a value.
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

/// Key names for the journal; `none` for no key.
fn names(keys: &[&str]) -> String {
    if keys.is_empty() {
        "none".to_string()
    } else {
        keys.join(",")
    }
}

/// One process's reload state (module doc).
pub(super) struct Reloader {
    file: Option<PathBuf>,
    immutable: Immutable,
    limits: StreamLimits,
    /// The stream slots a reload swaps the limits of; none for the `--ipc`
    /// core, which has none (its reload only checks and says).
    streams: Option<Arc<Slots>>,
    generation: u64,
}

impl Reloader {
    /// At start: `environment` is this process's, `limits` the ones in
    /// force (read from it).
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

    /// Read the file again and swap what changed, or keep everything
    /// (module doc). `environment` is this process's.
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
        // The `--ipc` core has no stream slots: it checks the limits and
        // applies none, so it names none.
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

    /// SIGHUP's whole turn: the manager told, the reload done, its line in
    /// the journal (`who` names the process).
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
