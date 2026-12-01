//! Each engine's off-home data: per-worker directories, one-time seeds and
//! read-only overlays (`SPAWN_*_DATA_DIR`).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use spawn_core::port::ViewedLaunch;

use super::bwrap::BwrapView;
use super::contexts::{
    AgyDataPlan, BindContext, ClaudeDataPlan, CodexDataPlan, EngineDataPlan, GeminiDataPlan,
};
use super::engines::{AgyBrain, AgyDataDir, AgyWorkerHome, ViewEngine};
use super::files::{
    copy_file_atomic_noclobber, ensure_dir_0700, ensure_empty_mount_file,
    write_file_atomic_noclobber,
};

impl BwrapView {
    /// Prepare off-home per-worker directories, one-time non-secret seeding,
    /// static read-only overlays, and `brain/` binding plan when
    /// `SPAWN_AGY_DATA_DIR` is enabled for `agy`.
    fn prepare_agy_data(
        data: &AgyDataDir,
        launch: &ViewedLaunch<'_>,
        host_engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<AgyDataPlan, String> {
        let (canonical_root, _worker_base, worker_home, worker_tmp) =
            prepare_worker_dirs(&data.root, "SPAWN_AGY_DATA_DIR", launch, ctx, home)?;
        ensure_dir_0700(&worker_home.join("brain"), "worker brain")?;
        let mut overlays = Vec::new();
        if data.home == AgyWorkerHome::PerWorker {
            for rel in [
                "installation_id",
                "jetski_state.pbtxt",
                "settings.json",
                "cache/onboarding.json",
            ] {
                let src = host_engine_home.join(rel);
                let dst = worker_home.join(rel);
                if std::fs::metadata(&src).is_ok_and(|meta| meta.is_file()) {
                    if let Some(parent) = dst.parent()
                        && parent != worker_home
                    {
                        ensure_dir_0700(parent, "worker cache dir")?;
                    }
                    copy_file_atomic_noclobber(&src, &dst, 0o600)?;
                }
            }
            let worker_bin = ensure_dir_0700(&worker_home.join("bin"), "worker bin")?;
            let host_bin = host_engine_home.join("bin");
            if let Ok(entries) = std::fs::read_dir(&host_bin) {
                for entry in entries.flatten() {
                    let src = entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&src) else {
                        continue;
                    };
                    if !meta.file_type().is_file() {
                        continue;
                    }
                    let dst = worker_bin.join(entry.file_name());
                    let mode = (meta.permissions().mode() & 0o700) | 0o600;
                    copy_file_atomic_noclobber(&src, &dst, mode)?;
                }
            }
            ensure_dir_0700(&worker_home.join("xdg-cache"), "worker xdg-cache")?;
            let builtin = host_engine_home.join("builtin");
            if std::fs::metadata(&builtin).is_ok_and(|meta| meta.is_dir()) {
                let canonical = std::fs::canonicalize(&builtin)
                    .map_err(|error| format!("{}: {error}", builtin.display()))?;
                overlays.push((canonical, "builtin"));
            }
            let oauth = host_engine_home.join("antigravity-oauth-token");
            if std::fs::metadata(&oauth).is_ok_and(|meta| meta.is_file()) {
                let canonical = std::fs::canonicalize(&oauth)
                    .map_err(|error| format!("{}: {error}", oauth.display()))?;
                ensure_empty_mount_file(&worker_home.join("antigravity-oauth-token"))?;
                overlays.push((canonical, "antigravity-oauth-token"));
            }
        }
        let shared_brain = match data.brain {
            AgyBrain::PerWorker => None,
            AgyBrain::Shared => {
                let shared = ensure_dir_0700(&canonical_root.join("brain"), "shared brain")?;
                Self::refuse_extra_target(&shared, "shared brain", ctx, home)?;
                Some(shared)
            }
        };
        Ok(AgyDataPlan {
            home: data.home,
            worker_home,
            worker_tmp,
            overlays,
            shared_brain,
        })
    }

    fn collect_ro_file_overlays(
        host_engine_home: &Path,
        worker_home: &Path,
        rels: &[&'static str],
    ) -> Result<Vec<(PathBuf, &'static str, bool)>, String> {
        let mut ro_overlays = Vec::new();
        for &rel in rels {
            let src = host_engine_home.join(rel);
            if std::fs::metadata(&src).is_ok_and(|meta| meta.is_file()) {
                let canonical = std::fs::canonicalize(&src)
                    .map_err(|error| format!("{}: {error}", src.display()))?;
                ensure_empty_mount_file(&worker_home.join(rel))?;
                ro_overlays.push((canonical, rel, false));
            }
        }
        Ok(ro_overlays)
    }

    /// Prepare off-home per-worker directories for Claude Code (`SPAWN_CLAUDE_DATA_DIR`),
    /// sharing only `<host_engine_home>/projects` writable for transcript ingestion
    /// and RO-binding non-mutable settings/plugins/credentials from `host_engine_home`.
    fn prepare_claude_data(
        root: &Path,
        launch: &ViewedLaunch<'_>,
        host_engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<ClaudeDataPlan, String> {
        let (_canonical_root, worker_base, worker_home, worker_tmp) =
            prepare_worker_dirs(root, "SPAWN_CLAUDE_DATA_DIR", launch, ctx, home)?;
        for subdir in [
            "todos",
            "tasks",
            "plans",
            "session-env",
            "debug",
            "telemetry",
            "shell-snapshots",
            "file-history",
            "paste-cache",
            "statsig",
            "cache",
            "backups",
            "sessions",
            "projects",
            "cc-socks",
            "run",
        ] {
            ensure_dir_0700(&worker_home.join(subdir), "claude worker subdir")?;
        }
        let host_projects_raw = host_engine_home.join("projects");
        let host_projects = ensure_dir_0700(&host_projects_raw, "claude host projects")?;
        let claude_json = worker_base.join("claude.json");
        write_file_atomic_noclobber(
            &claude_json,
            b"{\"hasCompletedOnboarding\":true,\"theme\":\"dark\"}\n",
            0o600,
        )?;
        ensure_empty_mount_file(&worker_home.join(".claude.json"))?;

        let mut ro_overlays = Self::collect_ro_file_overlays(
            host_engine_home,
            &worker_home,
            &["settings.json", "settings.local.json", ".credentials.json"],
        )?;
        let plugins = host_engine_home.join("plugins");
        if std::fs::metadata(&plugins).is_ok_and(|meta| meta.is_dir()) {
            let canonical = std::fs::canonicalize(&plugins)
                .map_err(|error| format!("{}: {error}", plugins.display()))?;
            ensure_dir_0700(&worker_home.join("plugins"), "claude worker plugins")?;
            ro_overlays.push((canonical, "plugins", true));
        }

        Ok(ClaudeDataPlan {
            worker_home,
            worker_tmp,
            host_projects,
            claude_json,
            ro_overlays,
        })
    }

    /// Prepare off-home per-worker directories for Codex (`SPAWN_CODEX_DATA_DIR`),
    /// sharing `<host_engine_home>/sessions` writable for rollout transcript ingestion
    /// and RO-binding `config.toml`/credentials from `host_engine_home`.
    fn prepare_codex_data(
        root: &Path,
        launch: &ViewedLaunch<'_>,
        host_engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<CodexDataPlan, String> {
        let (_canonical_root, _worker_base, worker_home, worker_tmp) =
            prepare_worker_dirs(root, "SPAWN_CODEX_DATA_DIR", launch, ctx, home)?;
        for subdir in ["sessions", "log", "cache", "run"] {
            ensure_dir_0700(&worker_home.join(subdir), "codex worker subdir")?;
        }
        let host_sessions =
            ensure_dir_0700(&host_engine_home.join("sessions"), "codex host sessions")?;
        let ro_overlays = Self::collect_ro_file_overlays(
            host_engine_home,
            &worker_home,
            &[
                "config.toml",
                "auth.json",
                "credentials.json",
                ".credentials.json",
            ],
        )?;
        Ok(CodexDataPlan {
            worker_home,
            worker_tmp,
            host_sessions,
            ro_overlays,
        })
    }

    /// Prepare off-home per-worker directories for Gemini (`SPAWN_GEMINI_DATA_DIR`),
    /// sharing `<host_engine_home>/sessions` writable for session logging and
    /// RO-binding settings/credentials from `host_engine_home`.
    fn prepare_gemini_data(
        root: &Path,
        launch: &ViewedLaunch<'_>,
        host_engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<GeminiDataPlan, String> {
        let (_canonical_root, _worker_base, worker_home, worker_tmp) =
            prepare_worker_dirs(root, "SPAWN_GEMINI_DATA_DIR", launch, ctx, home)?;
        for subdir in ["sessions", "tmp", "cache"] {
            ensure_dir_0700(&worker_home.join(subdir), "gemini worker subdir")?;
        }
        let host_sessions =
            ensure_dir_0700(&host_engine_home.join("sessions"), "gemini host sessions")?;
        let ro_overlays = Self::collect_ro_file_overlays(
            host_engine_home,
            &worker_home,
            &[
                "settings.json",
                "oauth_creds.json",
                "google_accounts.json",
                "installation_id",
            ],
        )?;
        Ok(GeminiDataPlan {
            worker_home,
            worker_tmp,
            host_sessions,
            ro_overlays,
        })
    }

    pub(super) fn prepare_data_plan(
        &self,
        engine: Option<ViewEngine>,
        launch: &ViewedLaunch<'_>,
        engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<Option<EngineDataPlan>, String> {
        let Some(engine) = engine else {
            return Ok(None);
        };
        match engine {
            ViewEngine::Agy => self
                .config
                .engines
                .agy_data()
                .map(|data| Self::prepare_agy_data(data, launch, engine_home, ctx, home))
                .transpose()
                .map(|opt| opt.map(EngineDataPlan::Agy)),
            ViewEngine::Claude => self
                .config
                .engines
                .data_dir(ViewEngine::Claude)
                .map(|root| Self::prepare_claude_data(root, launch, engine_home, ctx, home))
                .transpose()
                .map(|opt| opt.map(EngineDataPlan::Claude)),
            ViewEngine::Codex => self
                .config
                .engines
                .data_dir(ViewEngine::Codex)
                .map(|root| Self::prepare_codex_data(root, launch, engine_home, ctx, home))
                .transpose()
                .map(|opt| opt.map(EngineDataPlan::Codex)),
            ViewEngine::Gemini => self
                .config
                .engines
                .data_dir(ViewEngine::Gemini)
                .map(|root| Self::prepare_gemini_data(root, launch, engine_home, ctx, home))
                .transpose()
                .map(|opt| opt.map(EngineDataPlan::Gemini)),
        }
    }
}

pub(super) fn worker_key_for(launch: &ViewedLaunch<'_>, workspace_src: &Path) -> String {
    let raw_key = launch
        .worker_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map_or_else(
            || {
                workspace_src
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("worker")
                    .to_string()
            },
            str::to_string,
        );
    spawn_core::driver::sanitize_worker_key(&raw_key)
}

fn prepare_worker_dirs(
    root: &Path,
    label: &str,
    launch: &ViewedLaunch<'_>,
    ctx: &BindContext<'_>,
    home: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    let canonical_root = ensure_dir_0700(root, label)?;
    let worker_key = worker_key_for(launch, ctx.workspace_src);
    let workers_dir = ensure_dir_0700(&canonical_root.join("workers"), "workers dir")?;
    let worker_base = ensure_dir_0700(&workers_dir.join(&worker_key), "worker dir")?;
    let worker_home = ensure_dir_0700(&worker_base.join("home"), "worker home")?;
    let worker_tmp = ensure_dir_0700(&worker_base.join("tmp"), "worker tmp")?;
    for (path, what) in [(&worker_home, "worker home"), (&worker_tmp, "worker tmp")] {
        BwrapView::refuse_extra_target(path, what, ctx, home)?;
    }
    Ok((canonical_root, worker_base, worker_home, worker_tmp))
}
