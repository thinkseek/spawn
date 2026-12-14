//! The container fallback view ([`ContainerView`]), where nested `bwrap`
//! namespaces are blocked.

use std::path::Path;

use spawn_core::port::{EngineView, ViewedLaunch};

use super::config::ViewConfig;
use super::data::worker_key_for;
use super::engines::ViewEngine;
use super::files::{engine_tmpdir, ensure_dir_0700, make_engine_home};
use super::paths::{canonical_directory, path_word, prospective_canonical};
use super::program::is_executable;
use super::validate::validate_config_for;

/// Host filesystem fallback view used inside unprivileged containers where
/// nested `bwrap` namespaces are blocked by the container runtime.
///
/// Fails closed if constructed on a bare host without container runtime signals
/// ([`crate::container::detect_container`]). Gives each engine its own isolated
/// `TMPDIR` without remapping the workspace or creating nested namespaces.
#[derive(Debug, Clone)]
pub struct ContainerView {
    config: ViewConfig,
}

impl ContainerView {
    /// Construct a [`ContainerView`], failing closed unless container runtime
    /// signals are detected on the host.
    pub fn new(config: ViewConfig) -> Result<Self, String> {
        let container_env = config.container_env.clone();
        Self::new_with_detector(config, &|| {
            crate::container::detect_container(container_env.as_deref())
        })
    }

    /// Testable constructor taking a custom container detector.
    pub fn new_with_detector(
        config: ViewConfig,
        detect: &dyn Fn() -> crate::container::ContainerEnv,
    ) -> Result<Self, String> {
        validate_config_for(&config)?;
        let env = detect();
        if !env.in_container {
            return Err(
                "refusing ContainerView on a bare host: no container runtime detected; \
                 install or fix bwrap instead of disabling namespace isolation"
                    .to_string(),
            );
        }
        let sh = Path::new("/bin/sh");
        if !is_executable(sh) {
            return Err("/bin/sh is not executable".to_string());
        }
        Ok(Self { config })
    }

    /// What the view is configured with.
    #[must_use]
    pub fn config(&self) -> &ViewConfig {
        &self.config
    }
}

impl EngineView for ContainerView {
    fn name(&self) -> &'static str {
        "container"
    }

    fn canonical_workspace(&self) -> Option<&Path> {
        None
    }

    fn wrap(&self, launch: &ViewedLaunch<'_>) -> Result<Vec<String>, String> {
        let workspace = canonical_directory(Path::new(launch.workspace), "the workspace")?;
        let wanted = Path::new(launch.engine_home);
        let prospective = prospective_canonical(wanted)
            .map_err(|why| format!("the engine's home {}: {why}", wanted.display()))?;
        let engine_home = make_engine_home(wanted, &prospective)?;
        let engine = ViewEngine::parse(launch.engine);
        let data_root = engine.and_then(|kind| {
            self.config
                .engines
                .isolates_workers(kind)
                .then(|| self.config.engines.data_dir(kind))
                .flatten()
        });
        let worker_key = worker_key_for(launch, &workspace);
        let (tmpdir, runtime_dir) = if let Some(root) = data_root {
            let canonical_root = ensure_dir_0700(root, "engine data dir")?;
            let workers_dir = ensure_dir_0700(&canonical_root.join("workers"), "workers dir")?;
            let worker_base = ensure_dir_0700(&workers_dir.join(&worker_key), "worker dir")?;
            (
                ensure_dir_0700(&worker_base.join("tmp"), "worker tmp")?,
                ensure_dir_0700(&worker_base.join("run"), "worker runtime dir")?,
            )
        } else {
            let runtime_root =
                ensure_dir_0700(&engine_home.join(".spawn-run"), "engine runtime root")?;
            (
                engine_tmpdir(&engine_home)?,
                ensure_dir_0700(&runtime_root.join(&worker_key), "worker runtime dir")?,
            )
        };
        let unset_stmt = engine
            .map(ViewEngine::scrubbed_env_vars)
            .filter(|vars| !vars.is_empty())
            .map_or_else(String::new, |vars| format!("unset {};", vars.join(" ")));
        let extra_set = engine
            .and_then(ViewEngine::home_env_var)
            .map_or_else(String::new, |var| format!("{var}=\"$3\"; export {var};"));
        let script = format!(
            "TMPDIR=\"$1\"; XDG_RUNTIME_DIR=\"$2\"; export TMPDIR XDG_RUNTIME_DIR; \
             {unset_stmt} {extra_set} shift 4; exec \"$@\""
        );
        Ok(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            script,
            "spawn-container-view".to_string(),
            path_word(&tmpdir),
            path_word(&runtime_dir),
            path_word(&engine_home),
            "--".to_string(),
        ])
    }
}
