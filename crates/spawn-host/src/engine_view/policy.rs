//! The view's policies as the environment states them: how `$HOME` is
//! isolated, what of the host is inherited, and extra mounts.

use std::path::PathBuf;

/// How `$HOME` is isolated inside the filesystem view
/// (`SPAWN_SANDBOX_HOME_ISOLATION`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeIsolation {
    /// Mask known credential and sibling-engine paths below `$HOME` (default).
    #[default]
    Blacklist,
    /// Mask the entire `$HOME` with an empty tmpfs and re-bind only allowed
    /// paths (`SPAWN_SANDBOX_HOME_ISOLATION=whitelist`).
    Whitelist,
}

/// How host user configuration and toolchains are inherited inside the view
/// (`SPAWN_SANDBOX_INHERIT_HOST`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostInheritMode {
    /// Do not automatically expose `$HOME` toolchains or git config (default).
    #[default]
    Off,
    /// Automatically read-only bind safe host toolchains and secret-free
    /// `.gitconfig` (`SPAWN_SANDBOX_INHERIT_HOST=auto`).
    Auto,
}

/// An extra host path bound into the filesystem view
/// (`SPAWN_ENGINE_VIEW_WRITABLE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraMount {
    /// Host path to bind at the same path inside the view.
    pub path: PathBuf,
    /// `true` for `--bind` (`:rw`, the default); `false` for `--ro-bind` (`:ro`).
    pub writable: bool,
}
