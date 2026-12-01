//! One launch's plan ([`BwrapView::plan`]) and the `EngineView` port.

use std::path::{Path, PathBuf};

use spawn_core::port::{EngineView, ViewedLaunch};

use super::bwrap::{BwrapView, Plan};
use super::contexts::{BindContext, EngineDataPlan, PlannedBinds};
use super::engines::ViewEngine;
use super::files::{engine_tmpdir, ensure_dir_0700, make_engine_home};
use super::paths::{canonical_directory, prospective_canonical};
use super::program::is_executable;
use super::targets::prune_nested;

impl BwrapView {
    fn resolve_engine_home_for_plan(
        &self,
        engine: Option<ViewEngine>,
        wanted: &Path,
        ctx: &BindContext<'_>,
        directories: &[PathBuf],
        isolate_agy_workers: bool,
    ) -> Result<PathBuf, String> {
        let prospective = prospective_canonical(wanted)
            .map_err(|why| format!("the engine's home {}: {why}", wanted.display()))?;
        self.refuse_binds_for(engine, ctx, &prospective)?;
        let covered_by_tmpfs = directories
            .iter()
            .any(|mask| prospective.starts_with(mask) && prospective != *mask);

        if isolate_agy_workers && std::fs::symlink_metadata(wanted).is_ok() {
            let made = canonical_directory(wanted, "the engine's home")?;
            self.refuse_binds_for(engine, ctx, &made)?;
            Ok(made)
        } else if isolate_agy_workers && covered_by_tmpfs {
            Ok(prospective)
        } else {
            let made = make_engine_home(wanted, &prospective)?;
            self.refuse_binds_for(engine, ctx, &made)?;
            Ok(made)
        }
    }

    fn resolve_worker_runtime(
        &self,
        directories: &[PathBuf],
        engine_home: &Path,
        workspace: &Path,
        tmpdir: &Path,
    ) -> Result<PathBuf, String> {
        if let Ok(canon) = std::fs::canonicalize(&self.config.runtime_dir)
            && directories.contains(&canon)
            && canon != engine_home
            && canon != workspace
        {
            return Ok(canon);
        }
        ensure_dir_0700(&tmpdir.join("run"), "worker runtime dir")
    }

    /// The view of one launch: every target resolved now, the masks first
    /// and the writable binds last. Refused (an error) when the workspace
    /// or the engine's home cannot be bound without uncovering a mask, or
    /// cannot be made.
    pub fn plan(&self, launch: &ViewedLaunch<'_>) -> Result<Plan, String> {
        self.validate_config()?;
        let engine = ViewEngine::parse(launch.engine);
        let workspace = canonical_directory(Path::new(launch.workspace), "the workspace")?;
        let workspace_dest = self
            .config
            .canonical_workspace
            .as_deref()
            .unwrap_or(&workspace);
        let home =
            std::fs::canonicalize(&self.config.home).unwrap_or_else(|_| self.config.home.clone());
        let private = self.private_dir()?;
        let (all_directories, all_files, mut skipped) = self.targets_for(engine);
        let masked: Vec<&PathBuf> = all_directories.iter().chain(all_files.iter()).collect();
        let ctx = BindContext {
            workspace_src: &workspace,
            workspace_dest,
            private: &private,
            masked: &masked,
        };
        let (mut directories, files) = prune_nested(&all_directories, &all_files);

        let isolate_agy_workers = engine == Some(ViewEngine::Agy)
            && self.config.engines.isolates_workers(ViewEngine::Agy);
        let engine_home = self.resolve_engine_home_for_plan(
            engine,
            Path::new(launch.engine_home),
            &ctx,
            &directories,
            isolate_agy_workers,
        )?;
        self.omit_self_engine_mask(engine, &engine_home, &mut directories);

        let data_plan = self.prepare_data_plan(engine, launch, &engine_home, &ctx, &home)?;
        let mask_claude_cc_socks = if engine == Some(ViewEngine::Claude) && data_plan.is_none() {
            ensure_dir_0700(&engine_home.join("cc-socks"), "claude cc-socks")?;
            true
        } else {
            false
        };
        let mask_gemini_agy = engine == Some(ViewEngine::Gemini)
            && data_plan.is_none()
            && engine_home.join("antigravity-cli").exists();
        let tmpdir = match data_plan.as_ref().and_then(EngineDataPlan::worker_tmp) {
            Some(worker_tmp) => worker_tmp.to_path_buf(),
            None => engine_tmpdir(&engine_home)?,
        };
        let worker_runtime =
            self.resolve_worker_runtime(&directories, &engine_home, &workspace, &tmpdir)?;
        let extra_binds = self.resolve_extra_mounts(&ctx, &home, &engine_home)?;
        let host_inherit_binds =
            self.resolve_host_inherit_ro_binds(engine, &ctx, &home, &engine_home, &mut skipped)?;
        let engine_ro_binaries: Vec<(PathBuf, PathBuf)> = self
            .resolve_engine_ro_binaries(engine, &home, &engine_home, &ctx)
            .into_iter()
            .filter(|(_, dest)| {
                !host_inherit_binds
                    .iter()
                    .any(|(_, d)| d.is_dir() && dest.starts_with(d))
            })
            .collect();

        let mut words = vec![self.program.display().to_string()];
        self.append_root_prefix(&mut words)?;
        let masks = self.emit_mask_words(&directories, &files, &mut words)?;

        self.append_binds_and_env(
            &mut words,
            engine,
            launch,
            &PlannedBinds {
                home: &home,
                workspace_src: &workspace,
                workspace_dest,
                engine_home: &engine_home,
                tmpdir: &tmpdir,
                worker_runtime: &worker_runtime,
                data_plan: data_plan.as_ref(),
                mask_claude_cc_socks,
                mask_gemini_agy,
                extra_binds: &extra_binds,
                engine_ro_binaries: &engine_ro_binaries,
                host_inherit_binds: &host_inherit_binds,
            },
        );
        Ok(Plan {
            words,
            masks,
            tmpdir,
            skipped,
        })
    }
}

impl EngineView for BwrapView {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn canonical_workspace(&self) -> Option<&Path> {
        self.config.canonical_workspace.as_deref()
    }

    /// [`BwrapView::plan`]'s words; each skipped target said on the
    /// loop's standard error, one line for the launch.
    fn wrap(&self, launch: &ViewedLaunch<'_>) -> Result<Vec<String>, String> {
        if !is_executable(&self.program) {
            return Err(format!("{} is gone", self.program.display()));
        }
        let plan = self.plan(launch)?;
        if !plan.skipped.is_empty() {
            let said: Vec<String> = plan
                .skipped
                .iter()
                .map(|(path, why)| format!("{} ({why})", path.display()))
                .collect();
            eprintln!(
                "engine view: {} in {}: not masked: {}",
                launch.engine,
                launch.workspace,
                said.join(", ")
            );
        }
        Ok(plan.words)
    }
}
