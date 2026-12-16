//! SIGHUP reload watcher swapping [`crate::limits::Rates`] in place while
//! refusing changes to restart-only settings.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

pub use spawn_host::reload::{Outcome, read_file};
use spawn_host::systemd::Notify;

use crate::config::{Config, ConfigError, ENV_API_PER_WINDOW, ENV_ARTIFACT_PER_WINDOW};
use crate::gateway::Gateway;

const LOOK: Duration = Duration::from_millis(100);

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
                spawn_host::reload::notify_reload(
                    "spawn-node-gateway",
                    &notify,
                    || match read_file(live.config.reload_file.as_deref()) {
                        Ok(file) => live.apply(parse(&file), &gateway),
                        Err(reason) => Outcome::Failed { reason },
                    },
                );
            }
        })
}
