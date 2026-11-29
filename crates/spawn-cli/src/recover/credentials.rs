//! The engines' credentials file: where it is, and what it looked like
//! (a wait for an expired login clears when it changes).

use serde_json::{Value, json};

/// The engines' credentials file, as the loop's own environment names it.
pub(crate) fn credentials_path() -> Option<String> {
    resolve_credentials_path(crate::config::env_value)
}

/// [`credentials_path`] over the environment `lookup` reads, in the order
/// the engines' directory is chosen (`runtime`): `$SPAWN_CLAUDE_CONFIG_DIR`
/// (absolute, or `inherit`/`host` for `~/.claude`), else ambient
/// `$CLAUDE_CONFIG_DIR`, else the default managed isolated directory
/// (`$SPAWN_CLAUDE_DATA_DIR/config`, `$XDG_STATE_HOME/spawn/claude-config`,
/// or `$HOME/.local/state/spawn/claude-config`); `.credentials.json` in it.
pub(super) fn resolve_credentials_path(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let nonempty = |name: &str| lookup(name).filter(|value| !value.is_empty());
    match crate::runtime::claude_config_dir(nonempty) {
        Ok(Some(dir)) => Some(format!("{dir}/.credentials.json")),
        Ok(None) | Err(_) => {
            nonempty("HOME").map(|home| format!("{home}/.claude/.credentials.json"))
        }
    }
}

/// What the credentials file looked like: its path, modification time and
/// size. A wait for an expired login clears when this changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) path: String,
    pub(crate) mtime_ms: i64,
    pub(crate) size: u64,
}

impl Credentials {
    /// Read the file now; `None` when it cannot be read (a missing file is
    /// no observation, and the wait goes on).
    pub(crate) fn read(path: &str) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ms = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        Some(Self {
            path: path.to_string(),
            mtime_ms,
            size: meta.len(),
        })
    }

    pub(crate) fn json(&self) -> Value {
        json!({"path": self.path, "mtime_ms": self.mtime_ms, "size": self.size})
    }
}
