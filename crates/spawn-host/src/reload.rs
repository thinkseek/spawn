//! Shared SIGHUP reload outcome, `SPAWN_RELOAD_FILE` reader, and `sd_notify` lifecycle.

use std::collections::BTreeMap;
use std::path::Path;

use crate::systemd::{Notice, Notify};

/// Result of one SIGHUP reload attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Mutable allowances swapped in place.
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
    /// Formats the journal/`sd_notify` line naming only keys, never values.
    #[must_use]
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

/// Reads `SPAWN_RELOAD_FILE` in [`crate::env_file`]'s strict `NAME=value` grammar.
pub fn read_file(path: Option<&Path>) -> Result<BTreeMap<String, String>, String> {
    let path = path.ok_or_else(|| {
        "SPAWN_RELOAD_FILE is not set: there is no file to read again".to_string()
    })?;
    crate::env_file::read(path).map_err(|rule| format!("SPAWN_RELOAD_FILE {rule}"))
}

/// Runs one SIGHUP reload wrapped in `RELOADING=1` / `READY=1` notifications and stderr logging.
pub fn notify_reload(who: &str, notify: &Notify, run: impl FnOnce() -> Outcome) -> Outcome {
    notify.tell(Notice::Reloading);
    let outcome = run();
    let journal = outcome.line();
    eprintln!("{who}: {journal}");
    notify.tell(Notice::Ready(&journal));
    outcome
}
