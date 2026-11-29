//! What of the host a view inherits read-only: the engine's program chain,
//! safe toolchains and config, explicit paths, and extra mounts.

use std::path::{Path, PathBuf};

use super::bwrap::BwrapView;
use super::contexts::{BindContext, InheritCheckCtx};
use super::engines::ViewEngine;
use super::paths::{paths_overlap, prospective_canonical};
use super::policy::{HomeIsolation, HostInheritMode};
use super::program::collect_program_ro_binds;
use super::secrets::{
    dir_has_direct_secret_entry, gitconfig_has_no_inline_secrets, is_secret_candidate,
};

const AUTO_INHERIT_HOME_DIRS: &[&str] = &[
    ".rustup",
    ".cargo/bin",
    ".nvm",
    ".pyenv",
    ".asdf",
    ".mise",
    ".local/opt",
    ".local/share/mise",
];

const AUTO_INHERIT_HOME_FILES: &[&str] = &[".cargo/config.toml", ".cargo/config"];

impl BwrapView {
    pub(super) fn resolve_engine_ro_binaries(
        &self,
        engine: Option<ViewEngine>,
        home: &Path,
        engine_home: &Path,
        ctx: &BindContext<'_>,
    ) -> Vec<(PathBuf, PathBuf)> {
        if self.config.home_isolation != HomeIsolation::Whitelist {
            return Vec::new();
        }
        let Some(prog) = engine.and_then(|kind| self.config.engines.program(kind)) else {
            return Vec::new();
        };
        let Ok(canon) = std::fs::canonicalize(prog) else {
            return Vec::new();
        };
        if !std::fs::symlink_metadata(&canon).is_ok_and(|meta| meta.is_file()) {
            return Vec::new();
        }
        let forbidden = self.forbidden_home_targets_for(engine);
        let engine_homes = self.canonical_engine_homes_for(engine);
        let blocked = |path: &Path| {
            paths_overlap(path, ctx.private)
                || paths_overlap(path, engine_home)
                || engine_homes.iter().any(|dir| paths_overlap(path, dir))
                || forbidden.iter().any(|bad| paths_overlap(path, bad))
                || ctx
                    .masked
                    .iter()
                    .any(|mask| **mask != home && paths_overlap(path, mask))
        };
        if blocked(&canon) || is_secret_candidate(&canon) {
            return Vec::new();
        }
        let safe = |dest: &Path| dest.starts_with(home) && dest != home && !blocked(dest);
        collect_program_ro_binds(prog, &canon, &safe)
    }

    fn check_host_inherit_target(
        resolved: &Path,
        label: &str,
        ctx: &InheritCheckCtx<'_>,
    ) -> Result<(), String> {
        if paths_overlap(resolved, ctx.bind.private) {
            return Err(format!(
                "{label} {} overlaps the view's private directory {}",
                resolved.display(),
                ctx.bind.private.display()
            ));
        }
        if resolved == ctx.home || ctx.home.starts_with(resolved) {
            return Err(format!(
                "{label} {} holds or equals $HOME {}",
                resolved.display(),
                ctx.home.display()
            ));
        }
        if paths_overlap(resolved, ctx.engine_home)
            || ctx
                .engine_homes
                .iter()
                .any(|dir| paths_overlap(resolved, dir))
        {
            return Err(format!(
                "{label} {} overlaps an engine home",
                resolved.display()
            ));
        }
        if ctx.forbidden.iter().any(|bad| paths_overlap(resolved, bad))
            || ctx
                .bind
                .masked
                .iter()
                .any(|mask| **mask != ctx.home && paths_overlap(resolved, mask))
        {
            return Err(format!(
                "{label} {} overlaps a masked path",
                resolved.display()
            ));
        }
        if paths_overlap(resolved, ctx.bind.workspace_src)
            || paths_overlap(resolved, ctx.bind.workspace_dest)
        {
            return Err(format!(
                "{label} {} overlaps the workspace",
                resolved.display()
            ));
        }
        if is_secret_candidate(resolved) {
            return Err(format!(
                "{label} {} looks like a secret file or directory",
                resolved.display()
            ));
        }
        if resolved.is_dir() && dir_has_direct_secret_entry(resolved) {
            return Err(format!(
                "{label} {} directly contains a secret file; specify safe subpaths instead",
                resolved.display()
            ));
        }
        if resolved.file_name().and_then(|s| s.to_str()) == Some(".gitconfig")
            && let Ok(contents) = std::fs::read_to_string(resolved)
            && !gitconfig_has_no_inline_secrets(&contents)
        {
            return Err(format!(
                "{label} {} contains inline credentials or auth headers",
                resolved.display()
            ));
        }
        Ok(())
    }

    fn resolve_auto_inherit_entries<'a>(
        &self,
        rels: impl IntoIterator<Item = &'a str>,
        expect_dir: bool,
        ctx: &InheritCheckCtx<'_>,
        binds: &mut Vec<(PathBuf, PathBuf)>,
        skipped: &mut Vec<(PathBuf, String)>,
    ) {
        let label = if expect_dir {
            "auto-inherit path"
        } else {
            "auto-inherit file"
        };
        for rel in rels {
            let candidate = self.config.home.join(rel);
            if std::fs::symlink_metadata(&candidate).is_err() {
                continue;
            }
            let Ok(resolved) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if (expect_dir && !resolved.is_dir()) || (!expect_dir && !resolved.is_file()) {
                continue;
            }
            if let Err(why) = Self::check_host_inherit_target(&resolved, label, ctx) {
                skipped.push((candidate, why));
                continue;
            }
            let dest = prospective_canonical(&candidate)
                .ok()
                .filter(|p| p.starts_with(ctx.home) && p != ctx.home)
                .unwrap_or_else(|| resolved.clone());
            if dest != resolved
                && let Err(why) = Self::check_host_inherit_target(&dest, label, ctx)
            {
                skipped.push((candidate, why));
                continue;
            }
            if !binds.iter().any(|(_, existing)| existing == &dest) {
                binds.push((resolved, dest));
            }
        }
    }

    pub(super) fn resolve_host_inherit_ro_binds(
        &self,
        engine: Option<ViewEngine>,
        bind: &BindContext<'_>,
        home: &Path,
        engine_home: &Path,
        skipped: &mut Vec<(PathBuf, String)>,
    ) -> Result<Vec<(PathBuf, PathBuf)>, String> {
        let mut binds: Vec<(PathBuf, PathBuf)> = Vec::new();
        let forbidden = self.forbidden_home_targets_for(engine);
        let engine_homes = self.canonical_engine_homes_for(engine);
        let check_ctx = InheritCheckCtx {
            bind,
            home,
            engine_home,
            forbidden: &forbidden,
            engine_homes: &engine_homes,
        };

        if self.config.inherit_host == HostInheritMode::Auto
            && self.config.home_isolation == HomeIsolation::Whitelist
        {
            self.resolve_auto_inherit_entries(
                AUTO_INHERIT_HOME_DIRS.iter().copied(),
                true,
                &check_ctx,
                &mut binds,
                skipped,
            );
            self.resolve_auto_inherit_entries(
                AUTO_INHERIT_HOME_FILES
                    .iter()
                    .copied()
                    .chain([".gitconfig"]),
                false,
                &check_ctx,
                &mut binds,
                skipped,
            );
        }

        for raw in &self.config.inherit_host_paths {
            let resolved = std::fs::canonicalize(raw)
                .map_err(|error| format!("inherit host path {}: {error}", raw.display()))?;
            let meta = std::fs::symlink_metadata(&resolved)
                .map_err(|error| format!("inherit host path {}: {error}", resolved.display()))?;
            if !meta.is_dir() && !meta.is_file() {
                return Err(format!(
                    "inherit host path {} is neither a directory nor a regular file",
                    resolved.display()
                ));
            }
            Self::check_host_inherit_target(&resolved, "inherit host path", &check_ctx)?;
            if let Ok(prosp) = prospective_canonical(raw)
                && prosp != resolved
                && prosp.starts_with(home)
                && prosp != home
            {
                Self::check_host_inherit_target(&prosp, "inherit host path", &check_ctx)?;
                if !binds.iter().any(|(_, existing)| existing == &prosp) {
                    binds.push((resolved.clone(), prosp));
                }
            }
            if !binds.iter().any(|(_, existing)| existing == &resolved) {
                binds.push((resolved.clone(), resolved));
            }
        }

        Ok(binds)
    }

    pub(super) fn resolve_extra_mounts(
        &self,
        ctx: &BindContext<'_>,
        home: &Path,
        engine_home: &Path,
    ) -> Result<Vec<(PathBuf, bool)>, String> {
        let mut extra_binds = Vec::new();
        for mount in &self.config.extra_mounts {
            let resolved = std::fs::canonicalize(&mount.path)
                .map_err(|error| format!("extra mount {}: {error}", mount.path.display()))?;
            let meta = std::fs::symlink_metadata(&resolved)
                .map_err(|error| format!("extra mount {}: {error}", resolved.display()))?;
            if !meta.is_dir() && !meta.is_file() {
                return Err(format!(
                    "extra mount {} is neither a directory nor a regular file",
                    resolved.display()
                ));
            }
            Self::refuse_extra_target(&resolved, "extra mount", ctx, home)?;
            if paths_overlap(&resolved, engine_home) {
                return Err(format!(
                    "extra mount {} overlaps the engine's home {}",
                    resolved.display(),
                    engine_home.display()
                ));
            }
            extra_binds.push((resolved, mount.writable));
        }
        Ok(extra_binds)
    }
}
