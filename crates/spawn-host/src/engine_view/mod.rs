//! The filesystem view an engine without deny rules of its own runs in
//! (decision C2, N6; `Guard::Sandbox`): `bwrap`.
//!
//! Claude Code is kept off the host's credentials by the deny rules it is
//! handed at launch. agy (and any other `Guard::Sandbox` engine) has none,
//! so the Bridge starts it inside a view of the host's filesystem
//! ([`BwrapView`]) where the credentials, the other engines' homes, the
//! loop's environment files and every terminal server's socket are not
//! there. The launch script Herdr's pane runs ends in
//!
//! ```text
//! exec bwrap --ro-bind / / --dev /dev --proc /proc --die-with-parent --unshare-pid \
//!     <masks> --bind <ws> <ws> --bind <engine home> <engine home> \
//!     --setenv TMPDIR <TMPDIR> --chdir <ws> -- <runner> <engine> <args>
//! ```
//!
//! where `<TMPDIR>` is the engine's own, `<engine home>/.spawn-tmp`
//! ([`TMP_FALLBACK`], 0700): never the loop's shared `TMPDIR`, which other
//! host jobs write to and which is masked whole. It is writable through
//! the engine home's bind and never bound again: a second bind would
//! resolve its path anew when `bwrap` runs, after a writer outside the view
//! could swap it.
//!
//! where `<runner> <engine> <args>` is the usual `spawn run -- <engine>
//! <args>`: the runner stays the engine's parent, and writes the exit
//! status into the workspace, which is writable.
//!
//! Binding rules (probe under herdr 0.9.5 and bwrap 0.9.0):
//!
//! - **Never `--new-session`**: `setsid` takes the engine out of the pane's
//!   foreground process group, and Herdr's `agent.get` answers
//!   `agent_not_found`.
//! - **Always `--unshare-pid`**: the engine cannot `kill(2)` a host
//!   process; Herdr still detects it.
//! - Never `--unshare-net`, `--unshare-all` nor `--as-pid-1`.
//! - **Masks first, writable binds last**: everything is read-only
//!   (`--ro-bind / /`), each mask hides one path, and only then are the
//!   workspace and the engine's home (its `TMPDIR` inside) bound writable,
//!   each at its own exact path, so the Bridge reads the transcripts from
//!   the host where the engine writes them. Every writable bind is checked
//!   against every mask target, a nested one included; only the words leave
//!   out a mask inside another.
//! - **No writable bind overlaps a mask or the view's private directory**:
//!   a workspace that holds or lies in a masked path is refused, and so is
//!   an engine home that is or holds one (a misconfigured `SPAWN_AGY_HOME`
//!   of `~/.gemini`, `~/.claude` or `/run/keep` is refused, never
//!   unmasked). The one exception is an engine home below another engine's
//!   masked home (`ENGINE_HOMES`: `~/.gemini/antigravity-cli` under
//!   `~/.gemini`), bound back into the mask's empty tmpfs.
//!
//! The masks, resolved again at every launch ([`BwrapView::plan`]):
//!
//! - directories, each an empty `--tmpfs`: `/run/keep`, `/run/keep-test`,
//!   the whole `$XDG_RUNTIME_DIR`, the whole `/tmp` (the fleet's tmux
//!   sockets), the loop's shared `TMPDIR`, the Herdr session directory (`$XDG_CONFIG_HOME/herdr`, by
//!   default `~/.config/herdr`, which holds its socket: a client in the view
//!   could otherwise ask Herdr for a pane outside it), `~/.cc-socks` (and
//!   `$XDG_STATE_HOME/cc-socks` plus per-sandbox `<claude_home>/cc-socks`),
//!   `~/.claude`, every other engine's home (`~/.gemini` but for the engine's
//!   own home below it, `~/.config/antigravity`, `~/.codex`, `~/.hermes`),
//!   `~/.ssh`, `~/.gnupg`, `~/.config/gh`, `~/.aws`, `~/.config/anthropic`,
//!   `~/.config/spawn`, `~/.config/cloudflare` and `~/.config/observe3-private`
//!   (each `~/.config/<x>` also below `$XDG_CONFIG_HOME` when set elsewhere);
//! - regular files, each read-only bound over by a private empty 0444 file
//!   (never `/dev/null`, whose bind answers `EACCES` instead of reading
//!   empty), kept in a 0700 directory inside the masked runtime directory
//!   (`$XDG_RUNTIME_DIR/spawn-engine-view-<uid>`), so the engine can
//!   neither reach, rewrite nor swap it: the loop's `spawn.env` and every other `*.env*` and `env.sh` in
//!   the loop's directory (`~/.local/share/spawn-rsi`), `~/.claude.json`,
//!   `~/.pgpass`, `~/.netrc` and `~/.git-credentials`.
//!
//! Each target is canonicalized (`--tmpfs` over a symbolic link aborts
//! `bwrap`) and masked by what it resolves to: a directory by a tmpfs, a
//! regular file by the empty file. A missing target, or one of another
//! type (a socket, a fifo, a device), is skipped and said
//! ([`Plan::skipped`]): one missing target would abort `bwrap`.
//!
//! **Known residual:** a target missing at a launch that appears later is
//! visible to the engine already running (`--ro-bind / /` is live); the
//! next launch masks it.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bwrap;
mod config;
mod container;
mod contexts;
mod data;
mod engine_binds;
mod engines;
mod env;
mod files;
mod inherit;
mod launch;
mod layout;
mod mirror;
mod paths;
mod policy;
mod program;
mod refuse;
mod sandbox_wire;
mod secrets;
mod targets;
mod validate;
mod words;

#[cfg(test)]
mod tests;

pub use bwrap::{BwrapView, Mask, NativePlan, Plan};
pub use config::ViewConfig;
pub use container::ContainerView;
pub use engines::{AgyBrain, AgyDataDir, AgyWorkerHome, EnginePaths, EngineViews, ViewEngine};
pub use env::parse_extra_mounts;
pub use layout::{HOST_DIRECTORIES, TMP_FALLBACK};
pub use policy::{ExtraMount, HomeIsolation, HostInheritMode};
pub use secrets::gitconfig_has_no_inline_secrets;
