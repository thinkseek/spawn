//! SIGHUP reload watcher swapping [`crate::limits::Rates`] in place while
//! refusing changes to restart-only settings.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use spawn_host::systemd::{Notice, Notify};

use crate::config::{Config, ConfigError, ENV_API_PER_WINDOW, ENV_ARTIFACT_PER_WINDOW};
use crate::gateway::Gateway;

const LOOK: Duration = Duration::from_millis(100);

/// Result of one SIGHUP reload attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Allowances swapped in place.
    Reloaded {
        /// Reload generation count (starting at 1).
        generation: u64,
        /// Env var names whose values changed.
        keys: Vec<&'static str>,
    },
    /// Restart-only settings changed; reload refused.
    Refused {
        /// Restart-only env var names that differed.
        keys: Vec<&'static str>,
    },
    /// File read or config parse error; previous settings kept.
    Failed {
        /// Diagnostic reason (never contains secrets).
        reason: String,
    },
}

impl Outcome {
    /// Formats the journal/sd_notify line naming only keys, never values.
    pub fn line(&self) -> String {
        let names = |keys: &[&str]| {
            if keys.is_empty() {
                "none".to_string()
            } else {
                keys.join(",")
            }
        };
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

/// Reads `SPAWN_RELOAD_FILE` in [`spawn_host::env_file`]'s strict `NAME=value` grammar.
pub fn read_file(path: Option<&Path>) -> Result<BTreeMap<String, String>, String> {
    let path = path.ok_or_else(|| {
        "SPAWN_RELOAD_FILE is not set: there is no file to read again".to_string()
    })?;
    spawn_host::env_file::read(path).map_err(|rule| format!("SPAWN_RELOAD_FILE {rule}"))
}

/// Active configuration and reload generation counter.
pub struct Live {
    /// Active gateway configuration.
    pub config: Config,
    generation: u64,
}

impl Live {
    /// Initializes live config state at generation 0.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            generation: 0,
        }
    }

    /// Applies parsed reload `next` to `gateway` iff only rate allowances changed.
    pub fn apply(&mut self, next: Result<Config, ConfigError>, gateway: &Gateway) -> Outcome {
        let next = match next {
            Ok(next) => next,
            Err(error) => {
                return Outcome::Failed {
                    reason: error.message,
                };
            }
        };
        let refused = self.config.immutable_changes(&next);
        if !refused.is_empty() {
            return Outcome::Refused { keys: refused };
        }
        let keys = [
            (ENV_API_PER_WINDOW, self.config.rates.api != next.rates.api),
            (
                ENV_ARTIFACT_PER_WINDOW,
                self.config.rates.artifact != next.rates.artifact,
            ),
        ]
        .into_iter()
        .filter_map(|(k, changed)| changed.then_some(k))
        .collect();
        gateway.set_rates(next.rates);
        self.config.rates = next.rates;
        self.generation += 1;
        Outcome::Reloaded {
            generation: self.generation,
            keys,
        }
    }
}

/// Spawns the `gateway-reload` thread handling `hangup` until `stop` is raised.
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
