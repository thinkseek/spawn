//! The Layer-1 reload transaction's shared parts, for every `spawn`
//! process that rereads its unit's environment file on SIGHUP (`spawn
//! serve` and its `--ipc` core: serve/reload.rs; `spawn loop`:
//! commands/loops/reload.rs). Each process says which of its settings a
//! reload swaps and which it may not change; this module reads the file,
//! lays its values over the process's environment, holds the
//! startup-only settings as digests, and words the outcome.
//!
//! - The file is `SPAWN_RELOAD_FILE` (the unit's `EnvironmentFile=`), read
//!   in [`spawn_host::env_file`]'s narrow grammar; a file that cannot be
//!   read, or holds a line outside it, fails the whole reload.
//! - A value in the file wins over the process's; an empty value is unset.
//! - A startup-only setting ([`Immutable`]) is held as a SHA-256 of its
//!   value, never the value, so no URL or token is kept for this.
//! - Each outcome is one line naming keys only, never a value
//!   ([`Outcome::line`]).

use std::collections::BTreeMap;
use std::path::Path;

use sha2::{Digest, Sha256};

/// A setting's value by name; `None` for one unset or empty.
pub(crate) type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The assignments of the reload file `file` (`SPAWN_RELOAD_FILE`), or why
/// the reload fails: the reason names the variable and the rule, never the
/// path or a value.
pub(crate) fn read(file: Option<&Path>) -> Result<BTreeMap<String, String>, String> {
    let Some(path) = file else {
        return Err("SPAWN_RELOAD_FILE is not set: there is no file to read again".to_string());
    };
    spawn_host::env_file::read(path).map_err(|rule| format!("SPAWN_RELOAD_FILE {rule}"))
}

/// The settings after a reload: the file's value, else the process's; an
/// empty value reads as unset.
pub(crate) fn overlay<'a>(
    values: &'a BTreeMap<String, String>,
    environment: Lookup<'a>,
) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| {
        values
            .get(key)
            .cloned()
            .or_else(|| environment(key))
            .filter(|value| !value.is_empty())
    }
}

/// The settings a reload may not change, as they were at start: a SHA-256
/// of each one's value (none for one unset), never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Immutable(BTreeMap<&'static str, Option<Vec<u8>>>);

impl Immutable {
    /// `keys` as `lookup` sets them.
    pub(crate) fn from_lookup(keys: &[&'static str], lookup: Lookup<'_>) -> Self {
        Self(
            keys.iter()
                .map(|&key| {
                    let digest = lookup(key).map(|value| Sha256::digest(value.as_bytes()).to_vec());
                    (key, digest)
                })
                .collect(),
        )
    }

    /// The keys whose values differ in `next`.
    pub(crate) fn changed(&self, next: &Self) -> Vec<&'static str> {
        self.0
            .iter()
            .filter(|&(key, digest)| next.0.get(key) != Some(digest))
            .map(|(&key, _)| key)
            .collect()
    }
}

/// How one reload ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Swapped in: the generation now in force and the keys that changed.
    Reloaded {
        generation: u64,
        keys: Vec<&'static str>,
    },
    /// Settings a restart changes were changed: nothing is swapped. The
    /// keys are names only (a file's variable names), never values.
    Refused { keys: Vec<String> },
    /// The file could not be read, or a value does not parse: nothing is
    /// swapped.
    Failed { reason: String },
}

impl Outcome {
    /// The journal's line: key names only, never a value.
    pub(crate) fn line(&self) -> String {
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
fn names(keys: &[impl AsRef<str>]) -> String {
    if keys.is_empty() {
        "none".to_string()
    } else {
        keys.iter()
            .map(AsRef::as_ref)
            .collect::<Vec<&str>>()
            .join(",")
    }
}
