//! The fixed paths a view masks: below the user's home and wherever it is.

/// The directory below the engine's home that is its `TMPDIR` in the view.
pub const TMP_FALLBACK: &str = ".spawn-tmp";

/// The engines' homes masked below the user's home: the only masked
/// directories an engine's own home may lie below (re-bound writable into
/// the mask's tmpfs, `~/.gemini/antigravity-cli`), never equal to.
pub(super) const ENGINE_HOMES: &[&str] = &[".gemini", ".config/antigravity", ".codex", ".hermes"];

/// The directories masked below the user's home, as written (a
/// `.config/<x>` one also below `$XDG_CONFIG_HOME` when that is set).
pub(super) const HOME_DIRECTORIES: &[&str] = &[
    ".claude",
    ".local/state/spawn/claude-config",
    ".cc-socks",
    ".gemini",
    ".config/antigravity",
    ".codex",
    ".hermes",
    ".ssh",
    ".gnupg",
    ".config/gh",
    ".aws",
    ".config/anthropic",
    ".config/spawn",
    ".config/cloudflare",
    ".config/observe3-private",
];

/// The regular files masked below the user's home.
pub(super) const HOME_FILES: &[&str] = &[".claude.json", ".pgpass", ".netrc", ".git-credentials"];

/// The directories masked wherever the home is.
pub const HOST_DIRECTORIES: &[&str] = &["/run/keep", "/run/keep-test", "/tmp"];

/// The loop's directory below the user's home, whose environment files
/// (`*.env*`, `env.sh`) are masked.
pub(super) const LOOP_DIRECTORY: &str = ".local/share/spawn-rsi";
