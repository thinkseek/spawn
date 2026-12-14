//! Container fallback view ([`ContainerView`]) when nested `bwrap` namespaces are blocked.

use std::path::Path;

use spawn_core::port::{EngineView, ViewedLaunch};

use super::config::{ViewConfig, ViewEngine, validate_config_for};
use super::inherit::is_executable;
use super::plan::{
    canonical_directory, engine_tmpdir, ensure_dir_0700, make_engine_home, prospective_canonical,
    worker_key_for,
};

/// Host filesystem fallback view used inside unprivileged containers where nested `bwrap`
/// namespaces are blocked. Fails closed on bare hosts without container runtime signals.
#[derive(Debug, Clone)]
pub struct ContainerView {
    config: ViewConfig,
}

impl ContainerView {
    /// Construct a [`ContainerView`], failing closed unless container runtime signals are detected.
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
        if !detect().in_container {
            return Err(
                "refusing ContainerView on a bare host: no container runtime detected; \
                 install or fix bwrap instead of disabling namespace isolation"
                    .to_string(),
            );
        }
        if !is_executable(Path::new("/bin/sh")) {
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
        let data_root = engine.and_then(|k| {
            self.config
                .engines
                .isolates_workers(k)
                .then(|| self.config.engines.data_dir(k))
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
            .filter(|v| !v.is_empty())
            .map_or_else(String::new, |v| format!("unset {};", v.join(" ")));
        let extra_set = engine
            .and_then(ViewEngine::home_env_var)
            .map_or_else(String::new, |var| format!("{var}=\"$3\"; export {var};"));
        Ok(vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "TMPDIR=\"$1\"; XDG_RUNTIME_DIR=\"$2\"; export TMPDIR XDG_RUNTIME_DIR; \
                 {unset_stmt} {extra_set} shift 4; exec \"$@\""
            ),
            "spawn-container-view".into(),
            tmpdir.display().to_string(),
            runtime_dir.display().to_string(),
            engine_home.display().to_string(),
            "--".into(),
        ])
    }
}
