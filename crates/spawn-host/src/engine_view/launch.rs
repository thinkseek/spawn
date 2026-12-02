//! One launch's plan ([`BwrapView::plan`] / [`BwrapView::plan_native`]) and
//! the `EngineView` port.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use spawn_core::port::{EngineView, ViewedLaunch};
use spawn_sandbox::{ExecutionPlan, MountSpec, PreparedLaunch};

use super::bwrap::{BwrapView, Mask, NativePlan, Plan};
use super::contexts::{BindContext, EngineDataPlan, PlannedBinds};
use super::engines::ViewEngine;
use super::files::{engine_tmpdir, ensure_dir_0700, make_engine_home};
use super::paths::{canonical_directory, prospective_canonical};
use super::program::is_executable;
use super::targets::prune_nested;

impl Plan {
    /// Re-verify every identity pin carried by this legacy `Vec<String>`
    /// plan immediately before the words are handed to the launcher
    /// (Codex R5 P1-1).
    ///
    /// This is the String-path gate: it re-stats the shared `0444` empty
    /// mask file(s) and socket pins and compares `(dev, ino, uid, mode)`
    /// against the identity captured while emitting the words. It does NOT
    /// open live descriptors; callers that need the FD-pinned
    /// `--ro-bind-data` launch use [`BwrapView::prepare_launch`].
    pub fn verify_pinned_mounts(&self) -> Result<(), spawn_sandbox::SandboxError> {
        spawn_sandbox::verify_pinned_mounts_list(&self.pinned_mounts)
    }
}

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

    /// The OsString-native view of one launch: every target resolved now, the
    /// masks first and the writable binds last. The program word and every
    /// path argument are native [`OsString`]s, so non-UTF-8 path bytes survive
    /// planning. Refused (an error) when the workspace or the engine's home
    /// cannot be bound without uncovering a mask, or cannot be made.
    pub fn plan_native(&self, launch: &ViewedLaunch<'_>) -> Result<NativePlan, String> {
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

        let mut argv = vec![self.program.as_os_str().to_owned()];
        self.append_root_prefix(&mut argv)?;
        let (masks, pinned_mounts) = self.emit_mask_words(&directories, &files, &mut argv)?;

        self.append_binds_and_env(
            &mut argv,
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
                extra_binds: &extra_binds,
                engine_ro_binaries: &engine_ro_binaries,
                host_inherit_binds: &host_inherit_binds,
            },
        )?;
        Ok(NativePlan {
            argv,
            masks,
            pinned_mounts,
            tmpdir,
            skipped,
        })
    }

    /// The strict UTF-8 projection of [`BwrapView::plan_native`]: the legacy
    /// launch path speaks `Vec<String>`, and any non-UTF-8 argv word fails
    /// with a clear error instead of being lossily rounded.
    pub fn plan(&self, launch: &ViewedLaunch<'_>) -> Result<Plan, String> {
        let native = self.plan_native(launch)?;
        let words = native
            .argv
            .into_iter()
            .map(|arg| {
                arg.into_string()
                    .map_err(|raw| format!("non-UTF-8 bwrap argument: {}", raw.to_string_lossy()))
            })
            .collect::<Result<Vec<String>, String>>()?;
        // Re-verify the identity pins of the mask files on the legacy path
        // (Codex R4 P1-4): the shared 0444 empty file must still be the exact
        // zero-byte 0444 inode fstat'd while emitting the words. This runs
        // after the UTF-8 projection so the raw-byte rejection keeps its
        // established error precedence.
        spawn_sandbox::verify_pinned_mounts_list(&native.pinned_mounts)
            .map_err(|error| error.to_string())?;
        Ok(Plan {
            words,
            masks: native.masks,
            pinned_mounts: native.pinned_mounts,
            tmpdir: native.tmpdir,
            skipped: native.skipped,
        })
    }

    /// Convert a planned [`BwrapView`] launch into a unified
    /// [`spawn_sandbox::SandboxProfile`] so cgroups v2 limits, Landlock
    /// policies, seccomp profiles, and alternative backends (such as
    /// [`spawn_sandbox::MicroVmBackend`]) operate over the exact engine view.
    ///
    /// The native OsString argv is parsed directly (no lossy String round
    /// trip); environment **values** stay raw OsString bytes in
    /// [`spawn_sandbox::EnvPolicy::vars`], and only environment keys require
    /// strict UTF-8 (variable names are ASCII by contract).
    pub fn sandbox_profile(
        &self,
        launch: &ViewedLaunch<'_>,
        command: Vec<String>,
        isolation: spawn_sandbox::IsolationPolicy,
        limits: spawn_sandbox::ResourceLimits,
    ) -> Result<spawn_sandbox::SandboxProfile, String> {
        let native = self.plan_native(launch)?;
        let (mounts, vars, unset_vars, workdir) =
            parse_bwrap_os_args(&native.argv, &native.masks, Path::new(launch.workspace))?;
        Ok(spawn_sandbox::SandboxProfile {
            kind: spawn_sandbox::SandboxKind::Engine {
                engine_id: launch.engine.to_string(),
            },
            name: format!("spawn-engine-{}", launch.engine),
            workdir,
            mounts,
            env: spawn_sandbox::EnvPolicy {
                clear_env: false,
                vars,
                unset_vars,
                explicit_safe_keys: std::collections::BTreeSet::new(),
            },
            isolation,
            limits,
            command,
        })
    }

    /// Project a native view plan onto the unified
    /// [`spawn_sandbox::ExecutionPlan`] shape used by
    /// [`spawn_sandbox::ExecutionPlan::prepare_launch`].
    ///
    /// `NativePlan.argv[0]` is the `bwrap` program word (the same
    /// `self.program` used to construct the view); the remaining words are
    /// the bwrap arguments, ending in the literal `--` separator. The engine
    /// view emits its mounts directly through [`super::words`] rather than
    /// through [`spawn_sandbox::BwrapBackend::plan`], so the unified plan
    /// carries the identity pins but no [`spawn_sandbox::AuditedDir`]
    /// records (the view's directory masks are empty tmpfs mounts, not
    /// audited source trees). The launcher environment is empty on the
    /// [`std::process::Command`] because every workload environment variable
    /// is emitted as a bwrap `--setenv` word inside `argv`.
    fn execution_plan_from_native(&self, mut native: NativePlan) -> ExecutionPlan {
        let program_word = if native.argv.is_empty() {
            self.program.as_os_str().to_owned()
        } else {
            native.argv.remove(0)
        };
        // Pin `argv_index` values were captured against the full native argv
        // whose word 0 is the bwrap program; removing that word shifts every
        // remaining index down by one so `ExecutionPlan::prepare_launch`
        // splices the exact slot (Codex R6 P1-1).
        for pin in &mut native.pinned_mounts {
            if let Some(index) = pin.argv_index.as_mut() {
                *index = index.saturating_sub(1);
            }
        }
        ExecutionPlan {
            program: PathBuf::from(program_word),
            argv: native.argv,
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: native.pinned_mounts,
            audited_dirs: Vec::new(),
        }
    }

    /// Plan one engine launch and return a [`PreparedLaunch`] whose MaskFile
    /// slots are spliced to per-ordinal child descriptor windows (Codex R5
    /// P1-1, redesigned Codex R10 F1 and Codex R11 F1).
    ///
    /// For every mask pin the unified planner re-opens the `0444` empty mask
    /// source with `O_RDONLY|O_NOFOLLOW|O_CLOEXEC`, re-verifies its identity
    /// and empty-file contract, and DROPS that verification descriptor
    /// before returning: the parent process holds zero mask FDs. Each
    /// matching argv slot is rewritten from `--ro-bind <src> <dst>` to
    /// `--perms 0444 --ro-bind-data <fd> <dst>`; mask ordinal `m` (emission
    /// order) uses deterministic child fd `3 + m`, so K windows reference
    /// distinct fds `3..3+K-1` (bwrap consumes a `--ro-bind-data` descriptor
    /// per window, so one shared fd is not portable across bwrap builds).
    /// The returned command runs a trusted ABSOLUTE Perl/Python trampoline
    /// (`/usr/bin/perl` first, then `/bin/perl`, `/usr/bin/python3`,
    /// `/bin/python3`; `PATH` is never consulted) whose script synthesizes
    /// each fd from `/dev/null` with character-device verification, `dup2`
    /// alignment and CLOEXEC cleared, restores escaped interpreter-sensitive
    /// environment keys, and execs the resolved bwrap with the spliced
    /// projected argv. The R10 `/bin/sh` shared `exec 3</dev/null` shape is
    /// gone because the verification host's dash 0.5.10 cannot parse
    /// multi-digit fd prefixes. Tampering the host mask path after
    /// `prepare_launch` returns therefore cannot change the empty `0444`
    /// file bwrap mounts, and `verify_pinned_mounts` still fails closed on
    /// any later re-check.
    ///
    /// Inspect spliced coordinates through
    /// [`PreparedLaunch::target_args`] (plan-argv space);
    /// [`PreparedLaunch::command`] is the trusted interpreter command whose
    /// args add the `-e/-c <script> <esc-prefix> <k> <program>` prefix. The
    /// native argv already ends with `--`; append the workload
    /// (`/bin/sh -c ...` or the engine runner) with the
    /// [`PreparedLaunch::arg`] builder on a `mut` binding (it appends to both
    /// the target argv and the trampoline command) and then call
    /// [`PreparedLaunch::output`] (or `spawn`/`status`). The legacy string
    /// Bridge/pty launch path continues to use
    /// [`EngineView::wrap`](spawn_core::port::EngineView::wrap), which
    /// validates the pins but cannot carry the spliced descriptor windows
    /// through the string-based [`spawn_core::port::Launch`] descriptor.
    pub fn prepare_launch(&self, launch: &ViewedLaunch<'_>) -> Result<PreparedLaunch, String> {
        if !is_executable(&self.program) {
            return Err(format!("{} is gone", self.program.display()));
        }
        let native = self.plan_native(launch)?;
        let plan = self.execution_plan_from_native(native);
        plan.prepare_launch().map_err(|error| error.to_string())
    }
}

/// Walk native `BwrapView` OsString words (program skipped, `--` stops the
/// walk) and recover the unified profile pieces. Every mount flag is parsed as
/// its own [`MountSpec`] variant so best-effort `--ro-bind-try`, `--dir`,
/// and `--remount-ro` are not collapsed into strict binds.
///
/// Path arguments stay [`PathBuf`] (raw OsString bytes); `--setenv` values
/// stay raw [`OsString`] too so non-UTF-8 environment values (e.g. a
/// `RUSTUP_HOME` or `TMPDIR` containing arbitrary bytes) round-trip through
/// [`spawn_sandbox::EnvPolicy`], whose `vars` map is OsString-native since
/// Codex R4 P2-3. Only `--setenv`/`--unsetenv` **keys** remain strict UTF-8
/// (environment variable names are ASCII by contract).
type ParsedBwrapArgs = (
    Vec<MountSpec>,
    BTreeMap<String, OsString>,
    Vec<String>,
    Option<PathBuf>,
);

pub(super) fn parse_bwrap_os_args(
    words: &[OsString],
    masks: &[Mask],
    fallback_workdir: &Path,
) -> Result<ParsedBwrapArgs, String> {
    let mut mounts = Vec::new();
    let mut vars = BTreeMap::new();
    let mut unset_vars = Vec::new();
    // The native words normally carry `--chdir <workspace_dest>`; the
    // fallback keeps the launch workspace when no `--chdir` is present
    // (e.g. a probe-shaped word stream). `Option` lets a chdir-less probe
    // round-trip as `None` and emit no `--chdir` on re-plan.
    let mut workdir: Option<PathBuf> = Some(fallback_workdir.to_path_buf());
    let strict_utf8 = |raw: OsString| -> Result<String, String> {
        raw.into_string()
            .map_err(|bytes| format!("non-UTF-8 bwrap argument: {}", bytes.to_string_lossy()))
    };
    let mut idx = 1usize; // skip program binary
    while idx < words.len() {
        // Every bwrap flag is ASCII; only the argument words may carry raw
        // non-UTF-8 bytes, and those are handled as OsString/PathBuf below.
        let Some(flag) = words[idx].to_str() else {
            idx += 1;
            continue;
        };
        match flag {
            "--" => break,
            "--ro-bind" if idx + 2 < words.len() => {
                let src = PathBuf::from(words[idx + 1].clone());
                let dst = PathBuf::from(words[idx + 2].clone());
                if masks.contains(&Mask::File(dst.clone())) {
                    mounts.push(MountSpec::MaskFile {
                        empty_file: src,
                        dst,
                    });
                } else {
                    mounts.push(MountSpec::RoBind { src, dst });
                }
                idx += 3;
            }
            // `--ro-bind-try` is a distinct mount variant: collapsing it to
            // `RoBind` would make the re-planned argv demand a source that
            // the native plan treated as best-effort.
            "--ro-bind-try" if idx + 2 < words.len() => {
                mounts.push(MountSpec::RoBindTry {
                    src: PathBuf::from(words[idx + 1].clone()),
                    dst: PathBuf::from(words[idx + 2].clone()),
                });
                idx += 3;
            }
            "--bind" if idx + 2 < words.len() => {
                mounts.push(MountSpec::RwBind {
                    src: PathBuf::from(words[idx + 1].clone()),
                    dst: PathBuf::from(words[idx + 2].clone()),
                });
                idx += 3;
            }
            "--tmpfs" if idx + 1 < words.len() => {
                mounts.push(MountSpec::Tmpfs {
                    dst: PathBuf::from(words[idx + 1].clone()),
                    size_bytes: None,
                });
                idx += 2;
            }
            "--dev" if idx + 1 < words.len() => {
                mounts.push(MountSpec::Dev);
                idx += 2;
            }
            "--proc" if idx + 1 < words.len() => {
                mounts.push(MountSpec::Proc);
                idx += 2;
            }
            "--symlink" if idx + 2 < words.len() => {
                mounts.push(MountSpec::Symlink {
                    target: PathBuf::from(words[idx + 1].clone()),
                    link: PathBuf::from(words[idx + 2].clone()),
                });
                idx += 3;
            }
            "--dir" if idx + 1 < words.len() => {
                mounts.push(MountSpec::Dir {
                    dst: PathBuf::from(words[idx + 1].clone()),
                });
                idx += 2;
            }
            "--remount-ro" if idx + 1 < words.len() => {
                mounts.push(MountSpec::RemountRo {
                    dst: PathBuf::from(words[idx + 1].clone()),
                });
                idx += 2;
            }
            "--setenv" if idx + 2 < words.len() => {
                // Keys are environment variable names (ASCII by contract) and
                // stay strict UTF-8; values are arbitrary OsString bytes and
                // must survive unchanged (Codex R4 P2-3).
                let key = strict_utf8(words[idx + 1].clone())?;
                let value = words[idx + 2].clone();
                vars.insert(key, value);
                idx += 3;
            }
            "--unsetenv" if idx + 1 < words.len() => {
                unset_vars.push(strict_utf8(words[idx + 1].clone())?);
                idx += 2;
            }
            "--chdir" if idx + 1 < words.len() => {
                workdir = Some(PathBuf::from(words[idx + 1].clone()));
                idx += 2;
            }
            _ => idx += 1,
        }
    }
    Ok((mounts, vars, unset_vars, workdir))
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
    ///
    /// Codex R5 P1-1: before returning the legacy `Vec<String>` words this
    /// re-runs [`Plan::verify_pinned_mounts`] (the full identity check of
    /// every mask/socket pin captured while emitting the words), so a swapped
    /// or tampered shared mask file fails the launch instead of being bound.
    /// This String path validates pins pre-launch but does NOT pin live
    /// descriptors; callers that need the FD-backed
    /// `--ro-bind-data` guarantee (surviving an unlink/replace of the host
    /// mask path after planning) use [`BwrapView::prepare_launch`].
    fn wrap(&self, launch: &ViewedLaunch<'_>) -> Result<Vec<String>, String> {
        if !is_executable(&self.program) {
            return Err(format!("{} is gone", self.program.display()));
        }
        let plan = self.plan(launch)?;
        plan.verify_pinned_mounts()
            .map_err(|error| error.to_string())?;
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
