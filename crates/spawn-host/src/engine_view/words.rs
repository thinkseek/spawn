//! The `bwrap` words of a plan: the root prefix, the masks, the binds and
//! the environment.

use std::path::{Path, PathBuf};

use spawn_core::port::ViewedLaunch;
use spawn_sandbox::{MountSpec, emit_mount_args};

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
        let mut prefix_mounts = Vec::new();
        if let Some(target) = &self.config.canonical_workspace {
            match std::fs::symlink_metadata(target) {
                Ok(meta) if meta.is_dir() => {
                    prefix_mounts.push(MountSpec::RoBind {
                        src: PathBuf::from("/"),
                        dst: PathBuf::from("/"),
                    });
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
            prefix_mounts.push(MountSpec::RoBind {
                src: PathBuf::from("/"),
                dst: PathBuf::from("/"),
            });
        }
        prefix_mounts.extend([MountSpec::Dev, MountSpec::Proc]);
        emit_mount_args(&prefix_mounts, words).map_err(|err| err.to_string())?;
        words.extend(["--die-with-parent".to_string(), "--unshare-pid".to_string()]);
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
    ) -> Result<(), String> {
        let mut head_mounts = Vec::with_capacity(binds.host_inherit_binds.len() + 1);
        for (src, dest) in binds.host_inherit_binds {
            head_mounts.push(MountSpec::RoBind {
                src: src.clone(),
                dst: dest.clone(),
            });
        }
        head_mounts.push(MountSpec::RwBind {
            src: binds.workspace_src.to_path_buf(),
            dst: binds.workspace_dest.to_path_buf(),
        });
        emit_mount_args(&head_mounts, words).map_err(|err| err.to_string())?;

        let mut bound_dests: Vec<&Path> = vec![binds.workspace_dest];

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
                let mut none_masks = Vec::new();
                if engine == Some(ViewEngine::Claude) && binds.mask_claude_cc_socks {
                    none_masks.push(MountSpec::Tmpfs {
                        dst: binds.engine_home.join("cc-socks"),
                        size_bytes: None,
                    });
                }
                if engine == Some(ViewEngine::Gemini) && binds.mask_gemini_agy {
                    none_masks.push(MountSpec::Tmpfs {
                        dst: binds.engine_home.join("antigravity-cli"),
                        size_bytes: None,
                    });
                }
                emit_mount_args(&none_masks, words).map_err(|err| err.to_string())?;
                if let Some(var) = engine.and_then(ViewEngine::home_env_var) {
                    words.extend([
                        "--setenv".to_string(),
                        var.to_string(),
                        path_word(binds.engine_home),
                    ]);
                }
            }
        }

        Self::append_tail_mounts(words, binds)?;

        Self::append_engine_isolation_env(words, engine, binds);
        self.append_canonical_env(words, launch, binds);
        words.extend([
            "--chdir".to_string(),
            path_word(binds.workspace_dest),
            "--".to_string(),
        ]);
        Ok(())
    }

    fn append_tail_mounts(words: &mut Vec<String>, binds: &PlannedBinds<'_>) -> Result<(), String> {
        let mut tail_mounts =
            Vec::with_capacity(binds.extra_binds.len() + binds.engine_ro_binaries.len());
        for (resolved, writable) in binds.extra_binds {
            if *writable {
                tail_mounts.push(MountSpec::RwBind {
                    src: resolved.clone(),
                    dst: resolved.clone(),
                });
            } else {
                tail_mounts.push(MountSpec::RoBind {
                    src: resolved.clone(),
                    dst: resolved.clone(),
                });
            }
        }
        for (src, dest) in binds.engine_ro_binaries {
            tail_mounts.push(MountSpec::RoBind {
                src: src.clone(),
                dst: dest.clone(),
            });
        }
        emit_mount_args(&tail_mounts, words).map_err(|err| err.to_string())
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
