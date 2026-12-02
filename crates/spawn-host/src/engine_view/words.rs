//! The `bwrap` words of a plan: the root prefix, the masks, the binds and
//! the environment.
//!
//! Every word is a native [`OsString`]: path arguments are pushed as
//! `Path::as_os_str().to_owned()` and mount specs are serialized by
//! [`spawn_sandbox::emit_mount_args_os`], so non-UTF-8 paths survive the
//! native plan byte-for-byte. The strict UTF-8 projection happens only in
//! [`BwrapView::plan`](super::BwrapView::plan).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use spawn_core::port::ViewedLaunch;
use spawn_sandbox::{MountSpec, emit_mount_args_os};

use super::bwrap::{BwrapView, Mask};
use super::contexts::{EngineDataPlan, PlannedBinds};
use super::engines::ViewEngine;
use super::mirror::emit_root_mirror_for_target;

impl BwrapView {
    /// Build the root filesystem prefix and namespace flags.
    ///
    /// Host network namespace MUST remain shared (never pass `--unshare-net`)
    /// so sandboxed agents retain loopback access to `127.0.0.1:8791`
    /// (`model-relay` / local control plane per `#113`).
    pub(super) fn append_root_prefix(&self, words: &mut Vec<OsString>) -> Result<(), String> {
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
        emit_mount_args_os(&prefix_mounts, words).map_err(|err| err.to_string())?;
        words.push(OsString::from("--die-with-parent"));
        words.push(OsString::from("--unshare-pid"));
        Ok(())
    }

    fn append_canonical_env(
        &self,
        words: &mut Vec<OsString>,
        launch: &ViewedLaunch<'_>,
        binds: &PlannedBinds<'_>,
    ) {
        let Some(target) = &self.config.canonical_workspace else {
            // Codex R6 P2-6: without a canonical-workspace projection the
            // exit-file path is used verbatim (it is already an absolute host
            // path bound into the view's writable workspace); dropping it
            // would leave the engine unable to report its exit marker.
            if let Some(exit_file) = launch.exit_file {
                words.extend([
                    OsString::from("--setenv"),
                    OsString::from("SPAWN_EXIT_FILE"),
                    Path::new(exit_file).as_os_str().to_owned(),
                ]);
            }
            return;
        };
        let target_word = target.as_os_str().to_owned();
        words.extend([
            OsString::from("--setenv"),
            OsString::from("SPAWN_WORKSPACE"),
            target_word.clone(),
            OsString::from("--setenv"),
            OsString::from("SPAWN_SANDBOX_CANONICAL_WORKSPACE"),
            target_word.clone(),
            OsString::from("--setenv"),
            OsString::from("PWD"),
            target_word,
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
                    OsString::from("--setenv"),
                    OsString::from("SPAWN_EXIT_FILE"),
                    target.join(rel).as_os_str().to_owned(),
                ]);
            }
        }
    }

    fn append_engine_isolation_env(
        words: &mut Vec<OsString>,
        engine: Option<ViewEngine>,
        binds: &PlannedBinds<'_>,
    ) {
        words.extend([
            OsString::from("--setenv"),
            OsString::from("TMPDIR"),
            binds.tmpdir.as_os_str().to_owned(),
            OsString::from("--setenv"),
            OsString::from("XDG_RUNTIME_DIR"),
            binds.worker_runtime.as_os_str().to_owned(),
        ]);
        if let Some(engine) = engine {
            for var in engine.scrubbed_env_vars() {
                words.push(OsString::from("--unsetenv"));
                words.push(OsString::from(*var));
            }
        }
    }

    pub(super) fn append_binds_and_env(
        &self,
        words: &mut Vec<OsString>,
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
        emit_mount_args_os(&head_mounts, words).map_err(|err| err.to_string())?;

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
                emit_mount_args_os(&none_masks, words).map_err(|err| err.to_string())?;
                if let Some(var) = engine.and_then(ViewEngine::home_env_var) {
                    words.extend([
                        OsString::from("--setenv"),
                        OsString::from(var),
                        binds.engine_home.as_os_str().to_owned(),
                    ]);
                }
            }
        }

        Self::append_tail_mounts(words, binds)?;

        Self::append_engine_isolation_env(words, engine, binds);
        self.append_canonical_env(words, launch, binds);
        words.push(OsString::from("--chdir"));
        words.push(binds.workspace_dest.as_os_str().to_owned());
        words.push(OsString::from("--"));
        Ok(())
    }

    fn append_tail_mounts(
        words: &mut Vec<OsString>,
        binds: &PlannedBinds<'_>,
    ) -> Result<(), String> {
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
        emit_mount_args_os(&tail_mounts, words).map_err(|err| err.to_string())?;
        Ok(())
    }

    pub(super) fn emit_mask_words(
        &self,
        directories: &[PathBuf],
        files: &[PathBuf],
        words: &mut Vec<OsString>,
    ) -> Result<(Vec<Mask>, Vec<spawn_sandbox::PinnedMount>), String> {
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
        // The emitted pins carry the fstat identity of the shared 0444 empty
        // mask file (and of any socket pins); the caller verifies them again
        // on the legacy String plan path before launch (Codex R4 P1-4).
        let pinned_mounts = emit_mount_args_os(&mounts, words).map_err(|err| err.to_string())?;
        Ok((masks, pinned_mounts))
    }
}
