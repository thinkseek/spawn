//! The engines a view configures: their programs and off-home data roots.

use std::path::{Path, PathBuf};

use super::env::{clean_dir_env, resolve_program_env};

/// Closed set of agent engines whose filesystem views `engine_view` configures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ViewEngine {
    /// Antigravity CLI (`agy`).
    Agy,
    /// Anthropic Claude Code (`claude`).
    Claude,
    /// OpenAI Codex CLI (`codex`).
    Codex,
    /// Google Gemini CLI (`gemini`).
    Gemini,
}

impl ViewEngine {
    /// Every supported engine variant in canonical order.
    pub const ALL: [Self; 4] = [Self::Agy, Self::Claude, Self::Codex, Self::Gemini];

    /// Parse a launch engine identifier (`"agy"`, `"claude"`, `"codex"`, `"gemini"`).
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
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
            Self::Gemini => "gemini",
        }
    }

    /// Environment variable overriding this engine's executable path.
    #[must_use]
    pub const fn program_env_var(self) -> &'static str {
        match self {
            Self::Agy => "SPAWN_AGY_PROGRAM",
            Self::Claude => "SPAWN_CLAUDE_PROGRAM",
            Self::Codex => "SPAWN_CODEX_PROGRAM",
            Self::Gemini => "SPAWN_GEMINI_PROGRAM",
        }
    }

    /// Environment variable overriding this engine's off-home data root.
    #[must_use]
    pub const fn data_dir_env_var(self) -> &'static str {
        match self {
            Self::Agy => "SPAWN_AGY_DATA_DIR",
            Self::Claude => "SPAWN_CLAUDE_DATA_DIR",
            Self::Codex => "SPAWN_CODEX_DATA_DIR",
            Self::Gemini => "SPAWN_GEMINI_DATA_DIR",
        }
    }

    pub(super) const fn scrubbed_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["CODEX_HOME", "GEMINI_CLI_HOME"],
            Self::Agy => &["CLAUDE_CONFIG_DIR", "CODEX_HOME", "GEMINI_CLI_HOME"],
            Self::Codex => &["CLAUDE_CONFIG_DIR", "GEMINI_CLI_HOME"],
            Self::Gemini => &["CLAUDE_CONFIG_DIR", "CODEX_HOME"],
        }
    }

    pub(super) const fn home_env_var(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("CLAUDE_CONFIG_DIR"),
            Self::Codex => Some("CODEX_HOME"),
            Self::Gemini => Some("GEMINI_CLI_HOME"),
            Self::Agy => None,
        }
    }
}

/// Where per-worker `agy` `home/` and `tmp/` directories live when
/// `SPAWN_AGY_DATA_DIR` is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyWorkerHome {
    /// Isolate per-worker `home/` and `tmp/` under `<root>/workers/<id>`
    /// (default when `SPAWN_AGY_ISOLATE_WORKERS != "0"`).
    PerWorker,
    /// Bind the host `agy` home directly while keeping `<root>` for `brain/`
    /// (`SPAWN_AGY_ISOLATE_WORKERS=0`).
    Host,
}

/// Where `agy`'s `brain/` directory lives when `SPAWN_AGY_DATA_DIR` is
/// configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyBrain {
    /// Share `<root>/brain` across workers (default).
    Shared,
    /// Isolate each worker's `brain/` inside `<root>/workers/<id>/home/brain`
    /// (`SPAWN_AGY_ISOLATE_BRAIN=1|true|yes|on`).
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
    /// Construct an `agy` data root isolating worker `home/` + `tmp/` per
    /// worker while sharing `<root>/brain`.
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
                .map(str::trim)
                .map(str::to_ascii_lowercase)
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

/// Configured host executable and/or off-home data root for one engine inside
/// [`ViewConfig`](super::ViewConfig).
///
/// Absence (`None` on a field of [`EngineViews`]) means neither is configured,
/// so vacuous empty pairs are unrepresentable.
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
    /// Construct an [`EnginePaths`] when at least one of `program` or `data` is
    /// `Some`.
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
            Self::Program(program) | Self::Both { program, .. } => Some(program),
            Self::Data(_) => None,
        }
    }

    /// The off-home data configuration, if enabled.
    #[must_use]
    pub fn data(&self) -> Option<&D> {
        match self {
            Self::Data(data) | Self::Both { data, .. } => Some(data),
            Self::Program(_) => None,
        }
    }

    /// Mutable access to the off-home data configuration, if enabled.
    pub fn data_mut(&mut self) -> Option<&mut D> {
        match self {
            Self::Data(data) | Self::Both { data, .. } => Some(data),
            Self::Program(_) => None,
        }
    }
}

/// Per-engine executable paths and off-home data roots indexed cleanly by
/// engine, without illegal cross-engine isolation states.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineViews {
    /// Antigravity CLI (`agy`) binary and optional off-home data root.
    pub agy: Option<EnginePaths<AgyDataDir>>,
    /// Claude Code binary and optional off-home data root.
    pub claude: Option<EnginePaths<PathBuf>>,
    /// OpenAI Codex CLI binary and optional off-home data root.
    pub codex: Option<EnginePaths<PathBuf>>,
    /// Google Gemini CLI binary and optional off-home data root.
    pub gemini: Option<EnginePaths<PathBuf>>,
}

impl EngineViews {
    /// Read per-engine programs and off-home data roots from `lookup`.
    #[must_use]
    pub fn from_env(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let agy_program = resolve_program_env(
            lookup,
            ViewEngine::Agy.program_env_var(),
            ViewEngine::Agy.id(),
        );
        let agy_data = clean_dir_env(lookup, ViewEngine::Agy.data_dir_env_var())
            .map(|root| AgyDataDir::from_env(root, lookup));
        let claude_program = resolve_program_env(
            lookup,
            ViewEngine::Claude.program_env_var(),
            ViewEngine::Claude.id(),
        );
        let claude_data = clean_dir_env(lookup, ViewEngine::Claude.data_dir_env_var());
        let codex_program = resolve_program_env(
            lookup,
            ViewEngine::Codex.program_env_var(),
            ViewEngine::Codex.id(),
        );
        let codex_data = clean_dir_env(lookup, ViewEngine::Codex.data_dir_env_var());
        let gemini_program = resolve_program_env(
            lookup,
            ViewEngine::Gemini.program_env_var(),
            ViewEngine::Gemini.id(),
        );
        let gemini_data = clean_dir_env(lookup, ViewEngine::Gemini.data_dir_env_var());
        Self {
            agy: EnginePaths::from_parts(agy_program, agy_data),
            claude: EnginePaths::from_parts(claude_program, claude_data),
            codex: EnginePaths::from_parts(codex_program, codex_data),
            gemini: EnginePaths::from_parts(gemini_program, gemini_data),
        }
    }

    /// Executable path configured or resolved for `engine`.
    #[must_use]
    pub fn program(&self, engine: ViewEngine) -> Option<&Path> {
        match engine {
            ViewEngine::Agy => self.agy.as_ref().and_then(EnginePaths::program),
            ViewEngine::Claude => self.claude.as_ref().and_then(EnginePaths::program),
            ViewEngine::Codex => self.codex.as_ref().and_then(EnginePaths::program),
            ViewEngine::Gemini => self.gemini.as_ref().and_then(EnginePaths::program),
        }
    }

    /// Off-home data root directory path for `engine`.
    #[must_use]
    pub fn data_dir(&self, engine: ViewEngine) -> Option<&Path> {
        match engine {
            ViewEngine::Agy => self.agy_data().map(|data| data.root.as_path()),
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
            ViewEngine::Gemini => self
                .gemini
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

    /// Whether `engine` isolates per-worker `home/` and `tmp/` directories
    /// under an off-home data root.
    #[must_use]
    pub fn isolates_workers(&self, engine: ViewEngine) -> bool {
        match engine {
            ViewEngine::Agy => self
                .agy_data()
                .is_some_and(|data| data.home == AgyWorkerHome::PerWorker),
            ViewEngine::Claude | ViewEngine::Codex | ViewEngine::Gemini => {
                self.data_dir(engine).is_some()
            }
        }
    }

    /// Whether `agy` isolates `brain/` per worker under its off-home data root.
    #[must_use]
    pub fn isolates_agy_brain(&self) -> bool {
        self.agy_data()
            .is_some_and(|data| data.brain == AgyBrain::PerWorker)
    }

    /// Force `agy` `brain/` sharing (`AgyBrain::Shared`) when `SPAWN_AGY_DATA_DIR`
    /// is configured.
    pub fn disable_agy_brain_isolation(&mut self) {
        if let Some(data) = self.agy.as_mut().and_then(EnginePaths::data_mut) {
            data.brain = AgyBrain::Shared;
        }
    }

    /// Configured `(engine, root)` off-home data directories across every engine.
    pub fn data_dirs(&self) -> impl Iterator<Item = (ViewEngine, &Path)> {
        ViewEngine::ALL
            .into_iter()
            .filter_map(|engine| self.data_dir(engine).map(|root| (engine, root)))
    }
}
