//! Layer-1 reload for `spawn loop`: on SIGHUP (`ExecReload=`) the unit's
//! environment file (`SPAWN_RELOAD_FILE`) is read again, its values over
//! this process's environment, at the top of the next pass, where nothing
//! is under way, a standby's pass too. The reload is all or nothing
//! ([`crate::config_reload`]).
//!
//! - What a reload may change, from that pass on, and nothing else
//!   ([`reloadable`], [`Settings`]):
//!   - the dispatcher's stall bounds, `SPAWN_STALL_*_SECS`
//!     ([`dispatch::Bounds`]): the dispatcher runs again at that pass, so a
//!     shortened bound is acted on at once;
//!   - the free-space alert, `SPAWN_ALERT_DISK_LOW_GB` and
//!     `SPAWN_ALERT_DISK_OK_GB` (the margin it clears at, never under the
//!     threshold): the free space is read again at that pass;
//!   - the model relay engines launch behind, `SPAWN_MODEL_RELAY` and its
//!     models ([`RELAY_KEYS`]), for the engines launched after it, a start
//!     already prepared and waiting for its mount too: one already running
//!     keeps its own. A changed relay must be an http(s) URL naming a host,
//!     and is checked as the startup preflight checks one
//!     (`SPAWN_MODEL_PREFLIGHT`: `strict` refuses a relay that does not
//!     answer, `warn` launches the cheap profile's fallback, `off` asks
//!     nothing); a runtime built after the reload checks and uses it too.
//! - Any other variable whose value differs from the one in force refuses
//!   the whole reload, naming it; a restart applies it. The one in force
//!   is the file's as read at start (or at the last reload), else this
//!   process's: a variable the unit unsets (`UnsetEnvironment=`) but the
//!   file holds is in force as the file holds it, and refuses nothing
//!   while it stays so. Only SHA-256 digests of it are kept, never values.
//! - A value that does not parse, a margin under its threshold, or a relay
//!   that is malformed or refused fails the whole reload, naming the key
//!   and the rule, never the value. Refused or failed, the settings in
//!   force stay.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use sha2::{Digest, Sha256};
use spawn_core::bridge::{Bridge, ModelRelay};

use crate::config_reload::{Lookup, Outcome, overlay, read};
use crate::dispatch;
use crate::runtime::RelaySource;

/// The free-space alert's settings.
const DISK_KEYS: [&str; 2] = ["SPAWN_ALERT_DISK_LOW_GB", "SPAWN_ALERT_DISK_OK_GB"];

/// Whether a reload may change `key`: the stall bounds, the free-space
/// alert and the relay ([`RELAY_KEYS`]); every other key is a restart's.
fn reloadable(key: &str) -> bool {
    dispatch::Bounds::variables().contains(&key)
        || DISK_KEYS.contains(&key)
        || RELAY_KEYS.contains(&key)
}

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
    /// As the environment set it at start: the runtime reads and checks it
    /// itself (the startup preflight, which may move the cheap profile).
    /// The settings it read, for a reload to compare with.
    Boot(Option<ModelRelay>),
    /// As a reload set it: the settings the file read (what a later reload
    /// compares with and a rebuilt runtime checks again), and the relay
    /// their check left (what a running Bridge launches behind).
    Reloaded {
        read: Option<ModelRelay>,
        checked: Option<ModelRelay>,
    },
}

impl Relay {
    fn settings(&self) -> Option<&ModelRelay> {
        match self {
            Self::Boot(relay) | Self::Reloaded { read: relay, .. } => relay.as_ref(),
        }
    }

    /// Set a reloaded relay on `bridge`; a boot one is the Bridge's own.
    pub(super) fn apply(&self, bridge: &mut Bridge) {
        if let Self::Reloaded { checked, .. } = self {
            bridge.set_model_relay(checked.clone());
        }
    }

    /// Where a runtime built now takes its relay from.
    pub(super) fn source(&self) -> RelaySource {
        match self {
            Self::Boot(_) => RelaySource::Environment,
            Self::Reloaded { read, .. } => RelaySource::Reloaded(read.clone()),
        }
    }
}

/// How a reload checks a changed relay ([`crate::runtime::check_relay`]):
/// the relay engines launch behind, or why the reload fails.
pub(super) type Check<'a> =
    &'a dyn for<'l> Fn(Option<ModelRelay>, Lookup<'l>) -> Result<Option<ModelRelay>, String>;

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
    /// a changed relay is checked with `check`. An error names the key and
    /// its rule, never the value.
    fn next(
        &self,
        lookup: Lookup<'_>,
        check: Check<'_>,
    ) -> Result<(Self, Vec<&'static str>), String> {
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
            if let Some(relay) = &read {
                crate::runtime::valid_relay(relay)?;
            }
            let checked = check(read.clone(), lookup)?;
            Relay::Reloaded { read, checked }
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

/// A value's SHA-256; `None` for one unset or empty.
fn digest(value: Option<String>) -> Option<Vec<u8>> {
    value
        .filter(|value| !value.is_empty())
        .map(|value| Sha256::digest(value.as_bytes()).to_vec())
}

/// The file's variables as digests, with ONE entry per key the file names:
/// an explicit empty assignment (`KEY=`) is preserved as `None` rather
/// than dropped, so it can be compared against the process environment it
/// shadows (adding such a line, or removing one that shadowed an env
/// value, is a restart-only change and must refuse the reload).
fn digests(values: &BTreeMap<String, String>) -> BTreeMap<String, Option<Vec<u8>>> {
    values
        .iter()
        .map(|(key, value)| (key.clone(), digest(Some(value.clone()))))
        .collect()
}

/// One loop's reload state (module doc).
pub(super) struct Reloader {
    file: Option<PathBuf>,
    /// The file's variables in force, as digests (explicit empty
    /// assignments are `None`): as read at start (none when it could not be
    /// read then), or at the last reload.
    base: Option<BTreeMap<String, Option<Vec<u8>>>>,
    settings: Settings,
    generation: u64,
}

impl Reloader {
    /// At start: `settings` are the ones in force, and the file is read
    /// once for the values in force beside them.
    pub(super) fn new(file: Option<PathBuf>, settings: Settings) -> Self {
        let base = read(file.as_deref()).ok().map(|values| digests(&values));
        Self {
            file,
            base,
            settings,
            generation: 0,
        }
    }

    /// The settings in force: the start's, or the last reload's.
    pub(super) fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Read the file again and swap the settings in whole, or keep them
    /// (module doc). `environment` is this process's, `check` how a
    /// changed relay is checked.
    pub(super) fn reload(&mut self, environment: Lookup<'_>, check: Check<'_>) -> Outcome {
        let values = match read(self.file.as_deref()) {
            Ok(values) => values,
            Err(reason) => return Outcome::Failed { reason },
        };
        let lookup = overlay(&values, environment);
        let now = digests(&values);
        let base = self.base.clone().unwrap_or_default();
        // A key the base map names (even with a `None` digest for an
        // explicit empty assignment) stays in force as that digest; a key
        // absent from the base falls back to the process environment.
        let in_force = |key: &str| {
            base.get(key)
                .cloned()
                .unwrap_or_else(|| digest(environment(key)))
        };
        let refused: Vec<String> = base
            .keys()
            .chain(now.keys())
            .collect::<BTreeSet<&String>>()
            .into_iter()
            .filter(|key| {
                let key = key.as_str();
                !reloadable(key) && digest(lookup(key)) != in_force(key)
            })
            .cloned()
            .collect();
        if !refused.is_empty() {
            return Outcome::Refused { keys: refused };
        }
        let (next, keys) = match self.settings.next(&lookup, check) {
            Ok(next) => next,
            Err(reason) => return Outcome::Failed { reason },
        };
        self.settings = next;
        self.base = Some(now);
        self.generation += 1;
        Outcome::Reloaded {
            generation: self.generation,
            keys,
        }
    }
}

#[cfg(test)]
mod tests;
