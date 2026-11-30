//! Layer-1 reload for `spawn loop`: on SIGHUP (`ExecReload=`) the unit's
//! environment file (`SPAWN_RELOAD_FILE`) is read again, its values over
//! this process's environment, at the top of the next pass, where nothing
//! is under way. The reload is all or nothing ([`crate::config_reload`]).
//!
//! - What a reload changes, from that pass on ([`Settings`]):
//!   - the dispatcher's stall bounds, `SPAWN_STALL_*_SECS`
//!     ([`dispatch::Bounds`]);
//!   - the free-space alert, `SPAWN_ALERT_DISK_LOW_GB` and
//!     `SPAWN_ALERT_DISK_OK_GB` (the margin it clears at, never under the
//!     threshold);
//!   - the model relay engines launch behind, `SPAWN_MODEL_RELAY` and its
//!     models ([`RELAY_KEYS`]), for the engines launched after it: one
//!     already running keeps its own.
//! - What it may not change ([`IMMUTABLE`]): the database URL, the
//!   Bridge's worker and shard (the key of its lock), the Herdr session and
//!   shards, the workspace root and repository, the engines (the
//!   transcript archive's mask is built over their homes at start) and the
//!   credentials directory. A change to any refuses the whole reload; a
//!   restart applies it. Any other setting changes nothing until a restart.
//! - A value that does not parse, or a margin under its threshold, fails
//!   the whole reload, naming the key and the rule, never the value.
//!   Refused or failed, the settings in force stay.

use std::path::PathBuf;

use spawn_core::bridge::{Bridge, ModelRelay};

use crate::config_reload::{Immutable, Lookup, Outcome, overlay, read};
use crate::dispatch;

/// The settings a reload may not change: each is taken once, at start.
const IMMUTABLE: [&str; 10] = [
    "CREDENTIALS_DIRECTORY",
    "SPAWN_BRIDGE_SHARD",
    "SPAWN_DATABASE_URL",
    "SPAWN_ENGINES",
    "SPAWN_GIT_REPO",
    "SPAWN_HERDR_SESSION",
    "SPAWN_HERDR_SHARDS",
    "SPAWN_WORKER",
    "SPAWN_WORKSPACE_BACKEND",
    "SPAWN_WORKSPACE_ROOT",
];

/// The settings of the model relay ([`crate::runtime::resolve_model_relay`]),
/// in [`relay_changed`]'s order.
pub(super) const RELAY_KEYS: [&str; 7] = [
    "SPAWN_MODEL_RELAY",
    "SPAWN_CHEAP_MODEL",
    "SPAWN_SMALL_MODEL",
    "SPAWN_DEFAULT_MODEL",
    "SPAWN_SONNET_MODEL",
    "SPAWN_OPUS_MODEL",
    "SPAWN_SUBAGENT_MODEL",
];

/// The free-space alert's thresholds, in GiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Disk {
    /// Free space under this is an alert (0: never read).
    pub(super) low_gb: u64,
    /// The margin the alert clears at.
    pub(super) ok_gb: u64,
}

/// The model relay the next engine launches behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Relay {
    /// As the runtime built it at start, through its preflight (which may
    /// have moved the cheap profile): the settings it read, for a reload to
    /// compare with. Nothing is set on a Bridge.
    Boot(Option<ModelRelay>),
    /// As a reload set it: every Bridge, a rebuilt one too, gets it.
    Reloaded(Option<ModelRelay>),
}

impl Relay {
    fn settings(&self) -> Option<&ModelRelay> {
        match self {
            Self::Boot(relay) | Self::Reloaded(relay) => relay.as_ref(),
        }
    }

    /// Set a reloaded relay on `bridge`; a boot one is the Bridge's own.
    pub(super) fn apply(&self, bridge: &mut Bridge) {
        if let Self::Reloaded(relay) = self {
            bridge.set_model_relay(relay.clone());
        }
    }
}

/// What a reload swaps, in force as one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Settings {
    pub(super) bounds: dispatch::Bounds,
    pub(super) disk: Disk,
    pub(super) relay: Relay,
}

impl Settings {
    /// The settings in force at start: the bounds and thresholds as the
    /// loop read them, and the relay `environment` sets.
    pub(super) fn boot(bounds: dispatch::Bounds, disk: Disk, environment: Lookup<'_>) -> Self {
        Self {
            bounds,
            disk,
            relay: Relay::Boot(crate::runtime::resolve_model_relay(environment)),
        }
    }

    /// The settings `lookup` sets after `self`, and the keys that changed;
    /// an error names the key and its rule, never the value.
    fn next(&self, lookup: Lookup<'_>) -> Result<(Self, Vec<&'static str>), String> {
        let bounds = dispatch::Bounds::strict(lookup)?;
        let disk = Disk {
            low_gb: gib(lookup, "SPAWN_ALERT_DISK_LOW_GB", 0)?,
            ok_gb: gib(lookup, "SPAWN_ALERT_DISK_OK_GB", 45)?,
        };
        if disk.ok_gb < disk.low_gb {
            return Err(
                "SPAWN_ALERT_DISK_OK_GB must be at least SPAWN_ALERT_DISK_LOW_GB".to_string(),
            );
        }
        let read = crate::runtime::resolve_model_relay(lookup);
        let mut keys = self.bounds.changed(&bounds);
        if disk.low_gb != self.disk.low_gb {
            keys.push("SPAWN_ALERT_DISK_LOW_GB");
        }
        if disk.ok_gb != self.disk.ok_gb {
            keys.push("SPAWN_ALERT_DISK_OK_GB");
        }
        let moved = relay_changed(self.relay.settings(), read.as_ref());
        let relay = if moved.is_empty() {
            self.relay.clone()
        } else {
            Relay::Reloaded(read)
        };
        keys.extend(moved);
        Ok((
            Self {
                bounds,
                disk,
                relay,
            },
            keys,
        ))
    }
}

/// `key`'s whole number of GiB; `default` when unset.
fn gib(lookup: Lookup<'_>, key: &str, default: u64) -> Result<u64, String> {
    match lookup(key) {
        None => Ok(default),
        Some(text) => text
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("{key} must be a whole number of GiB")),
    }
}

/// The relay's keys whose values differ between `was` and `now`: turning
/// the relay on or off names `SPAWN_MODEL_RELAY` alone.
fn relay_changed(was: Option<&ModelRelay>, now: Option<&ModelRelay>) -> Vec<&'static str> {
    let (was, now) = match (was, now) {
        (None, None) => return Vec::new(),
        (Some(was), Some(now)) => (was, now),
        (None, Some(_)) | (Some(_), None) => return vec![RELAY_KEYS[0]],
    };
    let same = [
        was.url == now.url,
        was.cheap_model == now.cheap_model,
        was.small_model == now.small_model,
        was.default_model == now.default_model,
        was.sonnet_model == now.sonnet_model,
        was.opus_model == now.opus_model,
        was.subagent_model == now.subagent_model,
    ];
    RELAY_KEYS
        .iter()
        .zip(same)
        .filter(|(_, same)| !same)
        .map(|(key, _)| *key)
        .collect()
}

/// One loop's reload state (module doc).
pub(super) struct Reloader {
    file: Option<PathBuf>,
    immutable: Immutable,
    settings: Settings,
    generation: u64,
}

impl Reloader {
    /// At start: `environment` is this process's, `settings` the ones in
    /// force.
    pub(super) fn new(file: Option<PathBuf>, environment: Lookup<'_>, settings: Settings) -> Self {
        let set = |key: &str| environment(key).filter(|value| !value.is_empty());
        Self {
            file,
            immutable: Immutable::from_lookup(&IMMUTABLE, &set),
            settings,
            generation: 0,
        }
    }

    /// The settings in force: the start's, or the last reload's.
    pub(super) fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Read the file again and swap the settings in whole, or keep them
    /// (module doc). `environment` is this process's.
    pub(super) fn reload(&mut self, environment: Lookup<'_>) -> Outcome {
        let values = match read(self.file.as_deref()) {
            Ok(values) => values,
            Err(reason) => return Outcome::Failed { reason },
        };
        let lookup = overlay(&values, environment);
        let refused = self
            .immutable
            .changed(&Immutable::from_lookup(&IMMUTABLE, &lookup));
        if !refused.is_empty() {
            return Outcome::Refused { keys: refused };
        }
        let (next, keys) = match self.settings.next(&lookup) {
            Ok(next) => next,
            Err(reason) => return Outcome::Failed { reason },
        };
        self.settings = next;
        self.generation += 1;
        Outcome::Reloaded {
            generation: self.generation,
            keys,
        }
    }
}

#[cfg(test)]
mod tests;
