//! The `bwrap` words of a plan: the root prefix, the masks, the binds and
//! the environment.

use std::path::{Path, PathBuf};

use spawn_core::port::ViewedLaunch;

use super::bwrap::{BwrapView, Mask};
use super::contexts::{EngineDataPlan, PlannedBinds};
use super::engines::ViewEngine;
use super::mirror::emit_root_mirror_for_target;
use super::paths::path_word;

impl BwrapView {
    /// Build the root filesystem prefix and namespace flags.
    ///
    /// Host network namespace MUST remain shared (never pass `--unshare-net`)
    /// so sandboxed agents retain loopback access to `127.0.0.1:8791`
    /// (`model-relay` / local control plane per `#113`).
    pub(super) fn append_root_prefix(&self, words: &mut Vec<String>) -> Result<(), String> {
        if let Some(target) = &self.config.canonical_workspace {
            match std::fs::symlink_metadata(target) {
                Ok(meta) if meta.is_dir() => {
                    words.extend(["--ro-bind".to_string(), "/".to_string(), "/".to_string()]);
                }
                Ok(_) => {
                    return Err(format!(
                        "canonical workspace {} exists on host and is not a directory",
                        target.display()
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    emit_root_mirror_for_target(words, target)?;
                }
                Err(error) => {
                    return Err(format!("canonical workspace {}: {error}", target.display()));
                }
            }
        } else {
            words.extend(["--ro-bind".to_string(), "/".to_string(), "/".to_string()]);
        }
        words.extend([
            "--dev".to_string(),
            "/dev".to_string(),
            "--proc".to_string(),
            "/proc".to_string(),
            "--die-with-parent".to_string(),
            "--unshare-pid".to_string(),
        ]);
        Ok(())
    }

    fn append_canonical_env(
        &self,
        words: &mut Vec<String>,
        launch: &ViewedLaunch<'_>,
        binds: &PlannedBinds<'_>,
    ) {
        let Some(target) = &self.config.canonical_workspace else {
            return;
        };
        words.extend([
            "--setenv".to_string(),
            "SPAWN_WORKSPACE".to_string(),
            path_word(target),
            "--setenv".to_string(),
            "SPAWN_SANDBOX_CANONICAL_WORKSPACE".to_string(),
            path_word(target),
            "--setenv".to_string(),
            "PWD".to_string(),
            path_word(target),
        ]);
        if let Some(ef) = launch.exit_file {
            let ef_path = Path::new(ef);
            if let Some(rel) = ef_path
                .strip_prefix(Path::new(launch.workspace))
                .ok()
                .or_else(|| ef_path.strip_prefix(binds.workspace_src).ok())
                .filter(|rel| !rel.as_os_str().is_empty())
            {
                words.extend([
                    "--setenv".to_string(),
                    "SPAWN_EXIT_FILE".to_string(),
                    path_word(&target.join(rel)),
                ]);
            }
        }
    }

    fn append_engine_isolation_env(
        words: &mut Vec<String>,
        engine: Option<ViewEngine>,
        binds: &PlannedBinds<'_>,
    ) {
        words.extend([
            "--setenv".to_string(),
            "TMPDIR".to_string(),
            path_word(binds.tmpdir),
            "--setenv".to_string(),
            "XDG_RUNTIME_DIR".to_string(),
            path_word(binds.worker_runtime),
        ]);
        if let Some(engine) = engine {
            for var in engine.scrubbed_env_vars() {
                words.extend(["--unsetenv".to_string(), (*var).to_string()]);
            }
        }
    }

    pub(super) fn append_binds_and_env(
        &self,
        words: &mut Vec<String>,
        engine: Option<ViewEngine>,
        launch: &ViewedLaunch<'_>,
        binds: &PlannedBinds<'_>,
    ) {
        for (src, dest) in binds.host_inherit_binds {
            words.extend(["--ro-bind".to_string(), path_word(src), path_word(dest)]);
        }

        let mut bound_dests: Vec<&Path> = vec![binds.workspace_dest];
        words.extend([
            "--bind".to_string(),
            path_word(binds.workspace_src),
            path_word(binds.workspace_dest),
        ]);

        match binds.data_plan {
            Some(EngineDataPlan::Agy(plan)) => {
                Self::append_agy_binds(
                    words,
                    &mut bound_dests,
                    binds.engine_home,
                    binds.tmpdir,
                    plan,
                );
            }
            Some(EngineDataPlan::Claude(plan)) => {
                Self::append_claude_binds(
                    words,
                    &mut bound_dests,
                    binds.home,
                    binds.engine_home,
                    binds.tmpdir,
                    plan,
                );
            }
            Some(EngineDataPlan::Codex(plan)) => {
                Self::append_codex_binds(
                    words,
                    &mut bound_dests,
                    binds.engine_home,
                    binds.tmpdir,
                    plan,
                );
            }
            Some(EngineDataPlan::Gemini(plan)) => {
                Self::append_gemini_binds(
                    words,
                    &mut bound_dests,
                    binds.engine_home,
                    binds.tmpdir,
                    plan,
                );
            }
            None => {
                Self::append_default_engine_binds(
                    words,
                    &mut bound_dests,
                    binds.engine_home,
                    binds.tmpdir,
                );
                if engine == Some(ViewEngine::Claude) && binds.mask_claude_cc_socks {
                    words.extend([
                        "--tmpfs".to_string(),
                        path_word(&binds.engine_home.join("cc-socks")),
                    ]);
                }
                if engine == Some(ViewEngine::Gemini) && binds.mask_gemini_agy {
                    words.extend([
                        "--tmpfs".to_string(),
                        path_word(&binds.engine_home.join("antigravity-cli")),
                    ]);
                }
                if let Some(var) = engine.and_then(ViewEngine::home_env_var) {
                    words.extend([
                        "--setenv".to_string(),
                        var.to_string(),
                        path_word(binds.engine_home),
                    ]);
                }
            }
        }

        for (resolved, writable) in binds.extra_binds {
            let flag = if *writable { "--bind" } else { "--ro-bind" };
            words.extend([flag.to_string(), path_word(resolved), path_word(resolved)]);
        }
        for (src, dest) in binds.engine_ro_binaries {
            words.extend(["--ro-bind".to_string(), path_word(src), path_word(dest)]);
        }

        Self::append_engine_isolation_env(words, engine, binds);
        self.append_canonical_env(words, launch, binds);
        words.extend([
            "--chdir".to_string(),
            path_word(binds.workspace_dest),
            "--".to_string(),
        ]);
    }

    pub(super) fn emit_mask_words(
        &self,
        directories: &[PathBuf],
        files: &[PathBuf],
        words: &mut Vec<String>,
    ) -> Result<Vec<Mask>, String> {
        let mut masks = Vec::with_capacity(directories.len() + files.len());
        let mut mounts = Vec::with_capacity(directories.len() + files.len());
        for dir in directories {
            mounts.push(spawn_sandbox::MountSpec::Tmpfs {
                dst: dir.clone(),
                size_bytes: None,
            });
            masks.push(Mask::Directory(dir.clone()));
        }
        if !files.is_empty() {
            let empty = self.empty_file()?;
            for file in files {
                mounts.push(spawn_sandbox::MountSpec::MaskFile {
                    empty_file: empty.clone(),
                    dst: file.clone(),
                });
                masks.push(Mask::File(file.clone()));
            }
        }
        spawn_sandbox::emit_mount_args(&mounts, words).map_err(|err| err.to_string())?;
        Ok(masks)
    }
}
