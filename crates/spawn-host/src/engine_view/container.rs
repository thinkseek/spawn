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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::ContainerEnv;
    use crate::engine_view::EngineViews;
    use spawn_core::port::{EngineView, ViewedLaunch};
    use std::os::unix::fs::PermissionsExt as _;

    fn test_config(root: &Path) -> ViewConfig {
        let home = root.join("home");
        let runtime = root.join("run");
        let private_dir = runtime.join("spawn-engine-view-test");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&runtime).expect("runtime");
        ViewConfig {
            home,
            xdg_config_home: None,
            xdg_state_home: None,
            runtime_dir: runtime,
            host_directories: Vec::new(),
            loop_dirs: Vec::new(),
            extra_files: Vec::new(),
            host_tmpdir: None,
            private_dir,
            canonical_workspace: None,
            home_isolation: super::super::policy::HomeIsolation::Blacklist,
            extra_mounts: Vec::new(),
            inherit_host: super::super::policy::HostInheritMode::Off,
            inherit_host_paths: Vec::new(),
            engines: EngineViews::default(),
            path_env: None,
            container_env: None,
        }
    }

    fn docker_env() -> ContainerEnv {
        ContainerEnv {
            in_container: true,
            runtime: Some("docker".to_string()),
            signals: vec!["/.dockerenv".to_string()],
        }
    }

    fn bare_env() -> ContainerEnv {
        ContainerEnv {
            in_container: false,
            runtime: None,
            signals: Vec::new(),
        }
    }

    /// The optional container state must never be selected on a bare host:
    /// it provides no mount namespace, so constructing it outside a real
    /// outer container would silently remove isolation (three-state
    /// boundary, Workstream 3).
    #[test]
    fn container_view_fails_closed_on_a_bare_host() {
        let scratch = crate::Scratch::new("spawn-container-view-bare");
        let config = test_config(&scratch);
        let err = ContainerView::new_with_detector(config, &|| bare_env())
            .expect_err("ContainerView refuses without container signals");
        assert!(
            err.contains("refusing ContainerView on a bare host"),
            "unexpected error: {err}"
        );
    }

    /// Inside a detected outer container the view wraps the engine in a
    /// shell that gives it a private TMPDIR and runtime dir under its own
    /// engine home, scrubs the engine env, and execs the original command;
    /// it does not remap the workspace or expose host paths.
    #[test]
    fn container_view_wraps_with_isolated_tmp_and_runtime() {
        let scratch = crate::Scratch::new("spawn-container-view-wrap");
        let workspace = scratch.join("ws");
        let engine_home = scratch.join("engine-home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&engine_home).expect("engine home");
        let config = test_config(&scratch);
        let view = ContainerView::new_with_detector(config, &|| docker_env())
            .expect("container signals + /bin/sh make the view");
        assert_eq!(view.name(), "container");
        assert_eq!(view.canonical_workspace(), None);

        let launch = ViewedLaunch {
            engine: "agy",
            workspace: workspace.to_str().expect("ws utf8"),
            engine_home: engine_home.to_str().expect("home utf8"),
            worker_id: None,
            exit_file: None,
        };
        let argv = view.wrap(&launch).expect("wrap");
        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(argv[1], "-c");
        let script = &argv[2];
        assert!(script.contains("TMPDIR=\"$1\""), "script: {script}");
        assert!(
            script.contains("XDG_RUNTIME_DIR=\"$2\""),
            "script: {script}"
        );
        assert!(script.contains("exec \"$@\""), "script: {script}");
        // argv[3] is the shell's $0 label; $1/$2/$3 are the three dirs.
        assert_eq!(argv[3], "spawn-container-view");
        let tmpdir = Path::new(&argv[4]);
        let runtime_dir = Path::new(&argv[5]);
        assert!(
            tmpdir.starts_with(&engine_home),
            "tmp under engine home: {tmpdir:?}"
        );
        assert!(
            runtime_dir.starts_with(&engine_home),
            "runtime under engine home: {runtime_dir:?}"
        );
        assert_eq!(argv[6], engine_home.display().to_string());
        assert_eq!(argv[7], "--");
        // The wrapper creates the private dirs with owner-only modes.
        let mode = std::fs::metadata(tmpdir)
            .expect("tmpdir created")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "private TMPDIR must be 0700, got {mode:o}");
    }
}
