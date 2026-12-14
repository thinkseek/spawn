//! View configuration, engine policies, environment parsing, invariant validation, and secret checks.

use std::path::{Path, PathBuf};

use super::inherit::find_program_entry;
use super::plan::{paths_overlap, prospective_canonical, validate_abs_clean};

/// The directory below the engine's home that is its `TMPDIR` in the view.
pub const TMP_FALLBACK: &str = ".spawn-tmp";

/// The directories masked wherever the home is.
pub const HOST_DIRECTORIES: &[&str] = &["/run/keep", "/run/keep-test", "/tmp"];

pub(super) const ENGINE_HOMES: &[&str] = &[".gemini", ".config/antigravity", ".codex", ".hermes"];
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
pub(super) const HOME_FILES: &[&str] = &[".claude.json", ".pgpass", ".netrc", ".git-credentials"];
const LOOP_DIRECTORY: &str = ".local/share/spawn-rsi";

/// How `$HOME` is isolated inside the filesystem view (`SPAWN_SANDBOX_HOME_ISOLATION`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeIsolation {
    /// Mask known credential and sibling-engine paths below `$HOME` (default).
    #[default]
    Blacklist,
    /// Mask the entire `$HOME` with an empty tmpfs and re-bind only allowed paths.
    Whitelist,
}

/// How host user configuration and toolchains are inherited (`SPAWN_SANDBOX_INHERIT_HOST`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostInheritMode {
    /// Do not automatically expose `$HOME` toolchains or git config (default).
    #[default]
    Off,
    /// Automatically read-only bind safe host toolchains and secret-free `.gitconfig`.
    Auto,
}

/// An extra host path bound into the filesystem view (`SPAWN_ENGINE_VIEW_WRITABLE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraMount {
    /// Host path to bind at the same path inside the view.
    pub path: PathBuf,
    /// `true` for `--bind` (`:rw`, the default); `false` for `--ro-bind` (`:ro`).
    pub writable: bool,
}

/// Closed set of agent engines whose filesystem views `engine_view` configures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ViewEngine {
    /// Antigravity CLI (`agy`).
    Agy,
    /// Anthropic Claude Code (`claude`).
    Claude,
    /// OpenAI Codex CLI (`codex`).
    Codex,
}

impl ViewEngine {
    /// Every supported engine variant in canonical order.
    pub const ALL: [Self; 3] = [Self::Agy, Self::Claude, Self::Codex];

    /// Parse a launch engine identifier (`"agy"`, `"claude"`, `"codex"`).
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// Canonical engine identifier string.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// Environment variable overriding this engine's executable path.
    #[must_use]
    pub const fn program_env_var(self) -> &'static str {
        match self {
            Self::Agy => "SPAWN_AGY_PROGRAM",
            Self::Claude => "SPAWN_CLAUDE_PROGRAM",
            Self::Codex => "SPAWN_CODEX_PROGRAM",
        }
    }

    /// Environment variable overriding this engine's off-home data root.
    #[must_use]
    pub const fn data_dir_env_var(self) -> &'static str {
        match self {
            Self::Agy => "SPAWN_AGY_DATA_DIR",
            Self::Claude => "SPAWN_CLAUDE_DATA_DIR",
            Self::Codex => "SPAWN_CODEX_DATA_DIR",
        }
    }

    pub(super) const fn scrubbed_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["CODEX_HOME"],
            Self::Agy => &["CLAUDE_CONFIG_DIR", "CODEX_HOME"],
            Self::Codex => &["CLAUDE_CONFIG_DIR"],
        }
    }

    pub(super) const fn home_env_var(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("CLAUDE_CONFIG_DIR"),
            Self::Codex => Some("CODEX_HOME"),
            Self::Agy => None,
        }
    }
}

/// Where per-worker `agy` `home/` and `tmp/` directories live when `SPAWN_AGY_DATA_DIR` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyWorkerHome {
    /// Isolate per-worker `home/` and `tmp/` under `<root>/workers/<id>`.
    PerWorker,
    /// Bind the host `agy` home directly while keeping `<root>` for `brain/`.
    Host,
}

/// Where `agy`'s `brain/` directory lives when `SPAWN_AGY_DATA_DIR` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyBrain {
    /// Share `<root>/brain` across workers (default).
    Shared,
    /// Isolate each worker's `brain/` inside `<root>/workers/<id>/home/brain`.
    PerWorker,
}

/// Off-home data root configuration for `agy` (`SPAWN_AGY_DATA_DIR`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyDataDir {
    /// Root directory on the host where per-worker and shared state live.
    pub root: PathBuf,
    /// Whether per-worker `home/` + `tmp/` are isolated under [`Self::root`].
    pub home: AgyWorkerHome,
    /// Whether `brain/` is shared under [`Self::root`] or isolated per worker.
    pub brain: AgyBrain,
}

impl AgyDataDir {
    /// Construct an `agy` data root isolating worker `home/` + `tmp/` while sharing `<root>/brain`.
    #[must_use]
    pub fn per_worker(root: PathBuf) -> Self {
        Self {
            root,
            home: AgyWorkerHome::PerWorker,
            brain: AgyBrain::Shared,
        }
    }

    fn from_env(root: PathBuf, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let home = if lookup("SPAWN_AGY_ISOLATE_WORKERS")
            .as_deref()
            .map(str::trim)
            == Some("0")
        {
            AgyWorkerHome::Host
        } else {
            AgyWorkerHome::PerWorker
        };
        let brain = if matches!(
            lookup("SPAWN_AGY_ISOLATE_BRAIN")
                .as_deref()
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("1" | "true" | "yes" | "on")
        ) {
            AgyBrain::PerWorker
        } else {
            AgyBrain::Shared
        };
        Self { root, home, brain }
    }
}

/// Configured host executable and/or off-home data root for one engine inside [`ViewConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnginePaths<D = PathBuf> {
    /// Executable path only (`SPAWN_*_PROGRAM` or resolved default command).
    Program(PathBuf),
    /// Off-home data root only (`SPAWN_*_DATA_DIR`).
    Data(D),
    /// Both executable path and off-home data root are configured.
    Both {
        /// Engine executable path.
        program: PathBuf,
        /// Off-home data root configuration.
        data: D,
    },
}

impl<D> EnginePaths<D> {
    /// Construct an [`EnginePaths`] when at least one of `program` or `data` is `Some`.
    #[must_use]
    pub fn from_parts(program: Option<PathBuf>, data: Option<D>) -> Option<Self> {
        match (program, data) {
            (Some(program), Some(data)) => Some(Self::Both { program, data }),
            (Some(program), None) => Some(Self::Program(program)),
            (None, Some(data)) => Some(Self::Data(data)),
            (None, None) => None,
        }
    }

    /// The engine executable path, if resolved.
    #[must_use]
    pub fn program(&self) -> Option<&Path> {
        match self {
            Self::Program(p) | Self::Both { program: p, .. } => Some(p),
            Self::Data(_) => None,
        }
    }

    /// The off-home data configuration, if enabled.
    #[must_use]
    pub fn data(&self) -> Option<&D> {
        match self {
            Self::Data(d) | Self::Both { data: d, .. } => Some(d),
            Self::Program(_) => None,
        }
    }

    /// Mutable access to the off-home data configuration, if enabled.
    pub fn data_mut(&mut self) -> Option<&mut D> {
        match self {
            Self::Data(d) | Self::Both { data: d, .. } => Some(d),
            Self::Program(_) => None,
        }
    }
}

/// Per-engine executable paths and off-home data roots indexed by engine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineViews {
    /// Antigravity CLI (`agy`) binary and optional off-home data root.
    pub agy: Option<EnginePaths<AgyDataDir>>,
    /// Claude Code binary and optional off-home data root.
    pub claude: Option<EnginePaths<PathBuf>>,
    /// OpenAI Codex CLI binary and optional off-home data root.
    pub codex: Option<EnginePaths<PathBuf>>,
}

impl EngineViews {
    /// Read per-engine programs and off-home data roots from `lookup`.
    #[must_use]
    pub fn from_env(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let prog = |e: ViewEngine| resolve_program_env(lookup, e.program_env_var(), e.id());
        let dir = |e: ViewEngine| clean_dir_env(lookup, e.data_dir_env_var());
        Self {
            agy: EnginePaths::from_parts(
                prog(ViewEngine::Agy),
                dir(ViewEngine::Agy).map(|r| AgyDataDir::from_env(r, lookup)),
            ),
            claude: EnginePaths::from_parts(prog(ViewEngine::Claude), dir(ViewEngine::Claude)),
            codex: EnginePaths::from_parts(prog(ViewEngine::Codex), dir(ViewEngine::Codex)),
        }
    }

    /// Executable path configured or resolved for `engine`.
    #[must_use]
    pub fn program(&self, engine: ViewEngine) -> Option<&Path> {
        match engine {
            ViewEngine::Agy => self.agy.as_ref().and_then(EnginePaths::program),
            ViewEngine::Claude => self.claude.as_ref().and_then(EnginePaths::program),
            ViewEngine::Codex => self.codex.as_ref().and_then(EnginePaths::program),
        }
    }

    /// Off-home data root directory path for `engine`.
    #[must_use]
    pub fn data_dir(&self, engine: ViewEngine) -> Option<&Path> {
        match engine {
            ViewEngine::Agy => self.agy_data().map(|d| d.root.as_path()),
            ViewEngine::Claude => self
                .claude
                .as_ref()
                .and_then(EnginePaths::data)
                .map(PathBuf::as_path),
            ViewEngine::Codex => self
                .codex
                .as_ref()
                .and_then(EnginePaths::data)
                .map(PathBuf::as_path),
        }
    }

    /// Full `agy` off-home data root configuration, if enabled.
    #[must_use]
    pub fn agy_data(&self) -> Option<&AgyDataDir> {
        self.agy.as_ref().and_then(EnginePaths::data)
    }

    /// Whether `engine` isolates per-worker `home/` and `tmp/` under an off-home data root.
    #[must_use]
    pub fn isolates_workers(&self, engine: ViewEngine) -> bool {
        match engine {
            ViewEngine::Agy => self
                .agy_data()
                .is_some_and(|d| d.home == AgyWorkerHome::PerWorker),
            ViewEngine::Claude | ViewEngine::Codex => self.data_dir(engine).is_some(),
        }
    }

    /// Whether `agy` isolates `brain/` per worker under its off-home data root.
    #[must_use]
    pub fn isolates_agy_brain(&self) -> bool {
        self.agy_data()
            .is_some_and(|d| d.brain == AgyBrain::PerWorker)
    }

    /// Force `agy` `brain/` sharing (`AgyBrain::Shared`) when `SPAWN_AGY_DATA_DIR` is set.
    pub fn disable_agy_brain_isolation(&mut self) {
        if let Some(data) = self.agy.as_mut().and_then(EnginePaths::data_mut) {
            data.brain = AgyBrain::Shared;
        }
    }

    /// Configured `(engine, root)` off-home data directories across every engine.
    pub fn data_dirs(&self) -> impl Iterator<Item = (ViewEngine, &Path)> {
        ViewEngine::ALL
            .into_iter()
            .filter_map(|e| self.data_dir(e).map(|r| (e, r)))
    }
}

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
    /// Directories masked wherever the home is ([`HOST_DIRECTORIES`]).
    pub host_directories: Vec<PathBuf>,
    /// Loop directories whose `*.env*` and `env.sh` are masked.
    pub loop_dirs: Vec<PathBuf>,
    /// Extra regular files to mask.
    pub extra_files: Vec<PathBuf>,
    /// Shared host `TMPDIR` (masked whole; engine gets [`TMP_FALLBACK`]).
    pub host_tmpdir: Option<PathBuf>,
    /// Private 0700 directory inside `runtime_dir` holding the 0444 empty mask file.
    pub private_dir: PathBuf,
    /// Optional fixed workspace mount path inside the sandbox.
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
        let abs_env = |k| lookup(k).filter(|v| v.starts_with('/')).map(PathBuf::from);
        let home = abs_env("HOME")
            .or_else(|| crate::home::Home::of_account().path)
            .unwrap_or_else(|| PathBuf::from("/root"));
        let runtime_dir =
            abs_env("XDG_RUNTIME_DIR").unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
        let private_dir = runtime_dir.join(format!("spawn-engine-view-{uid}"));
        let canonical_workspace = lookup("SPAWN_SANDBOX_CANONICAL_WORKSPACE")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("off"))
            .map(|v| PathBuf::from(trim_trailing_slash(&v)));
        let home_isolation = if lookup("SPAWN_SANDBOX_HOME_ISOLATION")
            .as_deref()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("whitelist"))
        {
            HomeIsolation::Whitelist
        } else {
            HomeIsolation::Blacklist
        };
        let inherit_host = if lookup("SPAWN_SANDBOX_INHERIT_HOST")
            .as_deref()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("auto"))
        {
            HostInheritMode::Auto
        } else {
            HostInheritMode::Off
        };
        Self {
            xdg_config_home: abs_env("XDG_CONFIG_HOME"),
            xdg_state_home: abs_env("XDG_STATE_HOME"),
            host_directories: HOST_DIRECTORIES.iter().map(PathBuf::from).collect(),
            loop_dirs: vec![home.join(LOOP_DIRECTORY)],
            extra_files: Vec::new(),
            host_tmpdir: abs_env("TMPDIR"),
            private_dir,
            runtime_dir,
            home,
            canonical_workspace,
            home_isolation,
            extra_mounts: lookup("SPAWN_ENGINE_VIEW_WRITABLE")
                .map(|raw| parse_extra_mounts(&raw))
                .unwrap_or_default(),
            inherit_host,
            inherit_host_paths: lookup("SPAWN_SANDBOX_INHERIT_HOST_PATHS")
                .map(|raw| parse_inherit_host_paths(&raw))
                .unwrap_or_default(),
            engines: EngineViews::from_env(lookup),
            path_env: lookup("PATH"),
            container_env: lookup("container"),
        }
    }

    pub(super) fn directory_targets(&self) -> Vec<PathBuf> {
        let mut targets = self.host_directories.clone();
        targets.push(self.runtime_dir.clone());
        targets.push(self.private_dir.clone());
        if let Some(tmpdir) = &self.host_tmpdir {
            targets.push(tmpdir.clone());
        }
        let mut push_unique = |p: PathBuf| {
            if !targets.contains(&p) {
                targets.push(p);
            }
        };
        for rel in [
            ".config/herdr",
            ".config/herdr-core",
            ".local/state/herdr-core",
        ] {
            push_unique(self.home.join(rel));
        }
        if let Some(config) = &self.xdg_config_home {
            for name in ["herdr", "herdr-core"] {
                push_unique(config.join(name));
            }
        }
        if let Some(state) = &self.xdg_state_home {
            for rel in ["herdr-core", "spawn/claude-config", "cc-socks"] {
                push_unique(state.join(rel));
            }
        }
        for dir in HOME_DIRECTORIES {
            for target in self.below_home(dir) {
                push_unique(target);
            }
        }
        targets
    }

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

    pub(super) fn file_targets(&self) -> Vec<PathBuf> {
        let mut targets: Vec<PathBuf> = HOME_FILES.iter().map(|f| self.home.join(f)).collect();
        for dir in &self.loop_dirs {
            targets.push(dir.join("spawn.env"));
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut found: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.contains(".env") || n == "env.sh")
                })
                .map(|e| e.path())
                .collect();
            found.sort();
            targets.extend(found);
        }
        targets.extend(self.extra_files.iter().cloned());
        targets
    }
}

fn trim_trailing_slash(raw: &str) -> &str {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

fn clean_dir_env(lookup: &dyn Fn(&str) -> Option<String>, var: &str) -> Option<PathBuf> {
    lookup(var)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(trim_trailing_slash(&v)))
}

fn resolve_program_env(
    lookup: &dyn Fn(&str) -> Option<String>,
    var: &str,
    default_cmd: &str,
) -> Option<PathBuf> {
    let cmd = lookup(var)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default_cmd.to_string());
    find_program_entry(&cmd, lookup("PATH").as_deref())
}

/// Parse `SPAWN_ENGINE_VIEW_WRITABLE` entries separated by `,` (or legacy `:`), defaulting to `:rw`.
#[must_use]
pub fn parse_extra_mounts(raw: &str) -> Vec<ExtraMount> {
    let mut mounts = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((path, writable)) = entry
            .strip_suffix(":ro")
            .map(|p| (p, false))
            .or_else(|| entry.strip_suffix(":rw").map(|p| (p, true)))
        {
            let trimmed = trim_trailing_slash(path.trim());
            if !trimmed.is_empty() {
                mounts.push(ExtraMount {
                    path: PathBuf::from(trimmed),
                    writable,
                });
            }
        } else {
            for part in entry.split(':').map(str::trim).filter(|s| !s.is_empty()) {
                mounts.push(ExtraMount {
                    path: PathBuf::from(trim_trailing_slash(part)),
                    writable: true,
                });
            }
        }
    }
    mounts
}

fn parse_inherit_host_paths(raw: &str) -> Vec<PathBuf> {
    raw.split([',', ':'])
        .map(|s| trim_trailing_slash(s.trim()))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn validate_managed_root(
    root: &Path,
    label: &str,
    config: &ViewConfig,
    private_norm: &Path,
    home_norm: &Path,
) -> Result<(), String> {
    validate_abs_clean(root, label)?;
    let root_norm = prospective_canonical(root).unwrap_or_else(|_| root.to_path_buf());
    if root_norm == Path::new("/") {
        return Err(format!("{label} cannot resolve to /"));
    }
    if paths_overlap(root, &config.private_dir) || paths_overlap(&root_norm, private_norm) {
        return Err(format!(
            "{label} {} overlaps the view's private directory {}",
            root.display(),
            config.private_dir.display()
        ));
    }
    if config.home_isolation == HomeIsolation::Whitelist
        && (paths_overlap(root, &config.home) || paths_overlap(&root_norm, home_norm))
    {
        return Err(format!(
            "{label} {} overlaps $HOME {} in whitelist mode",
            root.display(),
            config.home.display()
        ));
    }
    Ok(())
}

pub(super) fn validate_config_for(config: &ViewConfig) -> Result<(), String> {
    let home_norm = prospective_canonical(&config.home).unwrap_or_else(|_| config.home.clone());
    let private_norm =
        prospective_canonical(&config.private_dir).unwrap_or_else(|_| config.private_dir.clone());
    if config.home_isolation == HomeIsolation::Whitelist
        && (config.home == Path::new("/") || home_norm == Path::new("/"))
    {
        return Err("HOME cannot be / in whitelist mode".to_string());
    }
    if let Some(target) = &config.canonical_workspace {
        validate_abs_clean(target, "canonical workspace")?;
        let target_norm = prospective_canonical(target).unwrap_or_else(|_| target.clone());
        if target_norm == Path::new("/") {
            return Err("canonical workspace cannot resolve to /".to_string());
        }
        for (other, label) in [
            (config.home.as_path(), "$HOME"),
            (home_norm.as_path(), "$HOME"),
            (Path::new("/run"), "/run"),
            (Path::new("/tmp"), "/tmp"),
            (config.private_dir.as_path(), "the view's private directory"),
            (private_norm.as_path(), "the view's private directory"),
            (config.runtime_dir.as_path(), "XDG_RUNTIME_DIR"),
        ] {
            if paths_overlap(target, other) || paths_overlap(&target_norm, other) {
                return Err(format!(
                    "canonical workspace {} overlaps {label} ({})",
                    target.display(),
                    other.display()
                ));
            }
        }
    }
    for (engine, root) in config.engines.data_dirs() {
        validate_managed_root(
            root,
            engine.data_dir_env_var(),
            config,
            &private_norm,
            &home_norm,
        )?;
    }
    for mount in &config.extra_mounts {
        validate_managed_root(
            &mount.path,
            "extra mount",
            config,
            &private_norm,
            &home_norm,
        )?;
    }
    for inherit_path in &config.inherit_host_paths {
        validate_abs_clean(inherit_path, "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry")?;
        let norm = prospective_canonical(inherit_path).unwrap_or_else(|_| inherit_path.clone());
        if norm == Path::new("/") {
            return Err(format!(
                "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry {} cannot resolve to /",
                inherit_path.display()
            ));
        }
        if paths_overlap(inherit_path, &config.private_dir) || paths_overlap(&norm, &private_norm) {
            return Err(format!(
                "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry {} overlaps the view's private directory {}",
                inherit_path.display(),
                config.private_dir.display()
            ));
        }
        if inherit_path == &config.home
            || norm == home_norm
            || config.home.starts_with(inherit_path)
            || home_norm.starts_with(&norm)
        {
            return Err(format!(
                "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry {} holds or equals $HOME {}",
                inherit_path.display(),
                config.home.display()
            ));
        }
    }
    Ok(())
}

pub(super) fn is_secret_candidate(path: &Path) -> bool {
    if path.components().any(|c| {
        matches!(c, std::path::Component::Normal(os)
        if matches!(
            os.to_string_lossy().to_ascii_lowercase().as_str(),
            ".ssh" | ".gnupg" | ".aws" | ".kube" | ".docker" | ".codex"
                | ".git-credentials" | ".pgpass" | ".netrc" | ".claude.json"
                | "antigravity-oauth-token"
        ))
    }) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let has_secret_ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "env" | "pem" | "key" | "p12" | "pfx" | "kdbx"));
    lower == ".env"
        || lower.starts_with(".env.")
        || has_secret_ext
        || matches!(
            lower.as_str(),
            "env.sh"
                | "auth.json"
                | "credentials"
                | "credentials.toml"
                | "credentials.json"
                | ".credentials.json"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | ".npmrc"
                | ".pypirc"
                | "antigravity-oauth-token"
        )
}

pub(super) fn dir_has_direct_secret_entry(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .is_some_and(|e| e.flatten().any(|entry| is_secret_candidate(&entry.path())))
}

fn has_url_userinfo(mut rest: &str) -> bool {
    while let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        let authority = after
            .split(['/', '?', '#', '"', '\'', ' ', '\t', '\\'])
            .next()
            .unwrap_or("");
        if authority.contains('@') {
            return true;
        }
        rest = after;
    }
    false
}

/// Reject `.gitconfig` files that embed URL credentials, auth headers, or inline passwords/tokens.
#[must_use]
pub fn gitconfig_has_no_inline_secrets(contents: &str) -> bool {
    for line in contents.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if has_url_userinfo(&lower)
            || [
                "extraheader",
                "authorization:",
                "bearer ",
                "ghp_",
                "github_pat_",
                "sk-ant-",
                "sk-proj-",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
        {
            return false;
        }
        if let Some((key, val)) = lower.split_once('=') {
            let (k, v) = (key.trim(), val.trim());
            if ["password", "token", "secret", "apikey", "api_key"]
                .iter()
                .any(|kw| k.contains(kw))
                || ((k == "helper" || k.ends_with(".helper")) && v.starts_with('!'))
            {
                return false;
            }
        }
    }
    true
}
