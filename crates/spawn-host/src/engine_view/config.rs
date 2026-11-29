//! What a view hides ([`ViewConfig`]) and the targets it names, as written.

use std::path::PathBuf;

use super::engines::EngineViews;
use super::env::{parse_extra_mounts, parse_inherit_host_paths, trim_trailing_slash};
use super::layout::{HOME_DIRECTORIES, HOME_FILES, HOST_DIRECTORIES, LOOP_DIRECTORY};
use super::policy::{ExtraMount, HomeIsolation, HostInheritMode};

/// What a view hides and where it keeps its own empty file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewConfig {
    /// The user's home (`$HOME`).
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, when set: its `herdr` and `herdr-core` are masked too.
    pub xdg_config_home: Option<PathBuf>,
    /// `$XDG_STATE_HOME`, when set: its `herdr-core` is masked too.
    pub xdg_state_home: Option<PathBuf>,
    /// The runtime directory (`$XDG_RUNTIME_DIR`, else `/run/user/<uid>`).
    pub runtime_dir: PathBuf,
    /// The directories masked wherever the home is ([`HOST_DIRECTORIES`];
    /// a test names its own beside them).
    pub host_directories: Vec<PathBuf>,
    /// The loop's directories, whose `*.env*` and `env.sh` are masked.
    pub loop_dirs: Vec<PathBuf>,
    /// More regular files to mask (the loop's environment file when it
    /// lies elsewhere).
    pub extra_files: Vec<PathBuf>,
    /// The `TMPDIR` the loop runs with (shared host scratch, which other
    /// host jobs write to): masked whole, never bound. The engine gets a
    /// `TMPDIR` of its own ([`TMP_FALLBACK`](super::TMP_FALLBACK)).
    pub host_tmpdir: Option<PathBuf>,
    /// A directory only this user enters, inside the masked runtime
    /// directory (`$XDG_RUNTIME_DIR/spawn-engine-view-<uid>`), where the
    /// empty file a regular file is masked by is kept. No writable bind
    /// may reach it.
    pub private_dir: PathBuf,
    /// Optional fixed workspace mount path inside the sandbox (e.g.
    /// `/workspace`, `SPAWN_SANDBOX_CANONICAL_WORKSPACE`).
    pub canonical_workspace: Option<PathBuf>,
    /// `$HOME` isolation policy (`SPAWN_SANDBOX_HOME_ISOLATION`).
    pub home_isolation: HomeIsolation,
    /// Additional mounts from `SPAWN_ENGINE_VIEW_WRITABLE`.
    pub extra_mounts: Vec<ExtraMount>,
    /// Safe host toolchain/config inheritance policy (`SPAWN_SANDBOX_INHERIT_HOST`).
    pub inherit_host: HostInheritMode,
    /// Explicit host paths read-only inherited (`SPAWN_SANDBOX_INHERIT_HOST_PATHS`).
    pub inherit_host_paths: Vec<PathBuf>,
    /// Per-engine executable paths and off-home data root configuration.
    pub engines: EngineViews,
    /// Host `PATH` used to resolve non-path programs such as `bwrap`.
    pub path_env: Option<String>,
    /// Outer container runtime hint (`container` env var, e.g. `podman`).
    pub container_env: Option<String>,
}

impl ViewConfig {
    /// The view of this host's user, from the environment `lookup` reads.
    pub fn from_env(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let uid = crate::current_uid();
        let home = lookup("HOME")
            .filter(|home| home.starts_with('/'))
            .map(PathBuf::from)
            .or_else(|| crate::home::Home::of_account().path)
            .unwrap_or_else(|| PathBuf::from("/root"));
        let runtime_dir = lookup("XDG_RUNTIME_DIR")
            .filter(|dir| dir.starts_with('/'))
            .map_or_else(|| PathBuf::from(format!("/run/user/{uid}")), PathBuf::from);
        let private_dir = runtime_dir.join(format!("spawn-engine-view-{uid}"));
        let canonical_workspace = lookup("SPAWN_SANDBOX_CANONICAL_WORKSPACE")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("off"))
            .map(|value| PathBuf::from(trim_trailing_slash(&value)));
        let home_isolation = match lookup("SPAWN_SANDBOX_HOME_ISOLATION")
            .as_deref()
            .map(str::trim)
        {
            Some(value) if value.eq_ignore_ascii_case("whitelist") => HomeIsolation::Whitelist,
            _ => HomeIsolation::Blacklist,
        };
        let extra_mounts = lookup("SPAWN_ENGINE_VIEW_WRITABLE")
            .map(|raw| parse_extra_mounts(&raw))
            .unwrap_or_default();
        let inherit_host = match lookup("SPAWN_SANDBOX_INHERIT_HOST")
            .as_deref()
            .map(str::trim)
        {
            Some(value) if value.eq_ignore_ascii_case("auto") => HostInheritMode::Auto,
            _ => HostInheritMode::Off,
        };
        let inherit_host_paths = lookup("SPAWN_SANDBOX_INHERIT_HOST_PATHS")
            .map(|raw| parse_inherit_host_paths(&raw))
            .unwrap_or_default();
        Self {
            xdg_config_home: lookup("XDG_CONFIG_HOME")
                .filter(|dir| dir.starts_with('/'))
                .map(PathBuf::from),
            xdg_state_home: lookup("XDG_STATE_HOME")
                .filter(|dir| dir.starts_with('/'))
                .map(PathBuf::from),
            host_directories: HOST_DIRECTORIES.iter().map(PathBuf::from).collect(),
            loop_dirs: vec![home.join(LOOP_DIRECTORY)],
            extra_files: Vec::new(),
            host_tmpdir: lookup("TMPDIR")
                .filter(|dir| dir.starts_with('/'))
                .map(PathBuf::from),
            private_dir,
            runtime_dir,
            home,
            canonical_workspace,
            home_isolation,
            extra_mounts,
            inherit_host,
            inherit_host_paths,
            engines: EngineViews::from_env(lookup),
            path_env: lookup("PATH"),
            container_env: lookup("container"),
        }
    }

    /// The directory targets, as written (not yet resolved).
    pub(super) fn directory_targets(&self) -> Vec<PathBuf> {
        let mut targets = self.host_directories.clone();
        targets.push(self.runtime_dir.clone());
        targets.push(self.private_dir.clone());
        if let Some(tmpdir) = &self.host_tmpdir {
            targets.push(tmpdir.clone());
        }
        for target in [
            self.home.join(".config/herdr"),
            self.home.join(".config/herdr-core"),
            self.home.join(".local/state/herdr-core"),
        ] {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        if let Some(config) = &self.xdg_config_home {
            for name in ["herdr", "herdr-core"] {
                let target = config.join(name);
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        if let Some(state) = &self.xdg_state_home {
            for rel in ["herdr-core", "spawn/claude-config", "cc-socks"] {
                let target = state.join(rel);
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        for dir in HOME_DIRECTORIES {
            for target in self.below_home(dir) {
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        targets
    }

    /// Directories holding Claude Code configuration/credentials below
    /// `$HOME` or `$XDG_STATE_HOME` (`~/.claude`, `~/.local/state/spawn/claude-config`,
    /// `$XDG_STATE_HOME/spawn/claude-config`). Masked from non-Claude engines;
    /// kept accessible or overlaid only for `claude`.
    pub(super) fn claude_config_targets(&self) -> Vec<PathBuf> {
        let mut paths = vec![
            self.home.join(".claude"),
            self.home.join(".local/state/spawn/claude-config"),
        ];
        if let Some(state) = &self.xdg_state_home {
            let target = state.join("spawn/claude-config");
            if !paths.contains(&target) {
                paths.push(target);
            }
        }
        paths
    }

    /// `dir` below the home, and below `$XDG_CONFIG_HOME` too for a
    /// `.config/<x>` one when that is set elsewhere.
    pub(super) fn below_home(&self, dir: &str) -> Vec<PathBuf> {
        let mut paths = vec![self.home.join(dir)];
        if let (Some(config), Some(rest)) = (&self.xdg_config_home, dir.strip_prefix(".config/")) {
            let other = config.join(rest);
            if !paths.contains(&other) {
                paths.push(other);
            }
        }
        paths
    }

    /// The regular-file targets, as written: the fixed ones and every
    /// environment file in the loop's directories now.
    pub(super) fn file_targets(&self) -> Vec<PathBuf> {
        let mut targets: Vec<PathBuf> =
            HOME_FILES.iter().map(|file| self.home.join(file)).collect();
        for dir in &self.loop_dirs {
            targets.push(dir.join("spawn.env"));
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut found: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.contains(".env") || name == "env.sh")
                })
                .map(|entry| entry.path())
                .collect();
            found.sort();
            targets.extend(found);
        }
        targets.extend(self.extra_files.iter().cloned());
        targets
    }
}
