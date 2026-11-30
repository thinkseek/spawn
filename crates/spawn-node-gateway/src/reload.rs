//! SIGHUP for the gateway (Layer 1, the unit's `ExecReload=`): the file the
//! unit's `EnvironmentFile=` names (`SPAWN_RELOAD_FILE`) is read again, its
//! values over the process's environment, and parsed as at start
//! ([`crate::config::Config`]). The pacing allowances
//! ([`crate::limits::Rates`]) are swapped in place; any other setting that
//! changed (the login's URL, the primary's key, the address, the workers:
//! [`crate::config::Config::immutable_changes`]) refuses the whole
//! reload, and what is in force stays, as it does when the file cannot be
//! read or a value does not parse. Each outcome is one journal line naming
//! settings only, never a value.
//!
//! Reloads run on a thread of their own (`watch`): reading the file can
//! stall, and the thread that drains on SIGTERM never waits for it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use spawn_host::systemd::{Notice, Notify};

use crate::config::{Config, ConfigError, ENV_API_PER_WINDOW, ENV_ARTIFACT_PER_WINDOW};
use crate::gateway::Gateway;

/// How often the reload thread looks at its flags.
const LOOK: Duration = Duration::from_millis(100);

/// How one reload ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Swapped in: the generation now in force, and the settings changed.
    Reloaded {
        /// Reloads swapped in since start: 1 for the first.
        generation: u64,
        /// The variables whose values changed.
        keys: Vec<&'static str>,
    },
    /// Settings only a restart changes were changed: nothing is swapped.
    Refused {
        /// The variables that changed.
        keys: Vec<&'static str>,
    },
    /// The file could not be read, or a value does not parse: nothing is
    /// swapped.
    Failed {
        /// What a start would say of it (never a secret).
        reason: String,
    },
}

impl Outcome {
    /// The journal's line: settings by name, never a value.
    pub fn line(&self) -> String {
        match self {
            Self::Reloaded { generation, keys } => format!(
                "config.reloaded generation={generation} keys={}",
                names(keys)
            ),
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

/// Variable names for the journal; `none` for no variable.
fn names(keys: &[&str]) -> String {
    if keys.is_empty() {
        "none".to_string()
    } else {
        keys.join(",")
    }
}

/// The `NAME=value` lines of the reload file (`path`), in
/// [`spawn_host::env_file`]'s narrow grammar, never sourced: a line systemd
/// could read otherwise fails the reload. The error names
/// `SPAWN_RELOAD_FILE` and the rule, never the file's path.
pub fn read_file(path: Option<&Path>) -> Result<BTreeMap<String, String>, String> {
    let path = path.ok_or_else(|| {
        "SPAWN_RELOAD_FILE is not set: there is no file to read again".to_string()
    })?;
    spawn_host::env_file::read(path).map_err(|rule| format!("SPAWN_RELOAD_FILE {rule}"))
}

/// The configuration in force and the reloads swapped in since start.
pub struct Live {
    /// The configuration in force: a reload swaps its allowances.
    pub config: Config,
    generation: u64,
}

impl Live {
    /// At start: `config` is in force, no reload swapped in yet.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            generation: 0,
        }
    }

    /// Apply `next` (the configuration a reload parsed) to `gateway`: the
    /// allowances are swapped, in the gateway and in the configuration in
    /// force, only when nothing else changed.
    pub fn apply(&mut self, next: Result<Config, ConfigError>, gateway: &Gateway) -> Outcome {
        let next = match next {
            Ok(next) => next,
            Err(error) => {
                return Outcome::Failed {
                    reason: error.message,
                };
            }
        };
        let current = &mut self.config;
        let refused = current.immutable_changes(&next);
        if !refused.is_empty() {
            return Outcome::Refused { keys: refused };
        }
        let keys = [
            (ENV_API_PER_WINDOW, current.rates.api != next.rates.api),
            (
                ENV_ARTIFACT_PER_WINDOW,
                current.rates.artifact != next.rates.artifact,
            ),
        ]
        .into_iter()
        .filter_map(|(key, changed)| changed.then_some(key))
        .collect();
        gateway.set_rates(next.rates);
        current.rates = next.rates;
        self.generation += 1;
        Outcome::Reloaded {
            generation: self.generation,
            keys,
        }
    }
}

/// Reload `live` on each SIGHUP (`hangup` set; two before one look are
/// one) on a thread of its own, `gateway-reload`, until `stop` is set: the
/// manager is told (`RELOADING=1`, then `READY=1` with the outcome's line)
/// and the line goes to the journal. `parse` is the configuration of the
/// process's environment with the file's values over it.
pub fn watch(
    mut live: Live,
    gateway: Arc<Gateway>,
    hangup: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    notify: Notify,
    parse: impl Fn(&BTreeMap<String, String>) -> Result<Config, ConfigError> + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("gateway-reload".to_string())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if !hangup.swap(false, Ordering::AcqRel) {
                    std::thread::sleep(LOOK);
                    continue;
                }
                notify.tell(Notice::Reloading);
                let outcome = match read_file(live.config.reload_file.as_deref()) {
                    Ok(file) => live.apply(parse(&file), &gateway),
                    Err(reason) => Outcome::Failed { reason },
                };
                let journal = outcome.line();
                eprintln!("spawn-node-gateway: {journal}");
                notify.tell(Notice::Ready(&journal));
            }
        })
}

#[cfg(test)]
mod tests;
