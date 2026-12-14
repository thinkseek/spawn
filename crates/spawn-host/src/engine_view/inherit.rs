//! Host read-only inheritance: program resolution, safe toolchains/config, and extra mounts.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::config::{
    HomeIsolation, HostInheritMode, ViewEngine, dir_has_direct_secret_entry,
    gitconfig_has_no_inline_secrets, is_secret_candidate,
};
use super::plan::{BindContext, BwrapView, paths_overlap, prospective_canonical};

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
const AUTO_INHERIT_HOME_FILES: &[&str] = &[".cargo/config.toml", ".cargo/config", ".gitconfig"];

struct InheritCheckCtx<'a> {
    bind: &'a BindContext<'a>,
    home: &'a Path,
    engine_home: &'a Path,
    forbidden: &'a [PathBuf],
    engine_homes: &'a [PathBuf],
}

pub(super) fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

pub(super) fn find_program_entry(program: &str, path_env: Option<&str>) -> Option<PathBuf> {
    if program.contains('/') {
        let path = PathBuf::from(program);
        return is_executable(&path).then_some(path);
    }
    let path_os = path_env.map(std::ffi::OsString::from)?;
    std::env::split_paths(&path_os)
        .map(|dir| dir.join(program))
        .find(|cand| is_executable(cand))
}

pub(super) fn find_program(program: &str, path_env: Option<&str>) -> Option<PathBuf> {
    find_program_entry(program, path_env).map(|p| std::fs::canonicalize(&p).unwrap_or(p))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn collect_program_ro_binds(
    prog: &Path,
    canon: &Path,
    safe: &dyn Fn(&Path) -> bool,
) -> Vec<(PathBuf, PathBuf)> {
    let mut binds: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut push_dest = |dest: PathBuf| {
        if safe(&dest) && !binds.iter().any(|(_, d)| d == &dest) {
            binds.push((canon.to_path_buf(), dest));
        }
    };
    push_dest(canon.to_path_buf());
    let mut cur = prog.to_path_buf();
    for _ in 0..16 {
        if let (Some(parent), Some(name)) = (cur.parent(), cur.file_name())
            && let Ok(cp) = std::fs::canonicalize(parent)
        {
            push_dest(cp.join(name));
        }
        if let Ok(prosp) = prospective_canonical(&cur) {
            push_dest(prosp);
        }
        push_dest(cur.clone());
        let Ok(target) = std::fs::read_link(&cur) else {
            break;
        };
        let next = if target.is_absolute() {
            target
        } else {
            cur.parent().unwrap_or_else(|| Path::new("/")).join(target)
        };
        cur = lexical_normalize(&next);
    }
    binds
}

fn canonical_dir_or_file(raw: &Path, label: &str) -> Result<PathBuf, String> {
    let resolved =
        std::fs::canonicalize(raw).map_err(|err| format!("{label} {}: {err}", raw.display()))?;
    let meta = std::fs::symlink_metadata(&resolved)
        .map_err(|err| format!("{label} {}: {err}", resolved.display()))?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(format!(
            "{label} {} is neither a directory nor a regular file",
            resolved.display()
        ));
    }
    Ok(resolved)
}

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
        let Some(prog) = engine.and_then(|k| self.config.engines.program(k)) else {
            return Vec::new();
        };
        let Ok(canon) = std::fs::canonicalize(prog) else {
            return Vec::new();
        };
        if !std::fs::symlink_metadata(&canon).is_ok_and(|m| m.is_file()) {
            return Vec::new();
        }
        let forbidden = self.forbidden_home_targets_for(engine);
        let engine_homes = self.canonical_engine_homes_for(engine);
        let blocked = |p: &Path| {
            paths_overlap(p, ctx.private)
                || paths_overlap(p, engine_home)
                || engine_homes.iter().any(|d| paths_overlap(p, d))
                || forbidden.iter().any(|b| paths_overlap(p, b))
                || ctx
                    .masked
                    .iter()
                    .any(|m| **m != home && paths_overlap(p, m))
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
            || ctx.engine_homes.iter().any(|d| paths_overlap(resolved, d))
        {
            return Err(format!(
                "{label} {} overlaps an engine home",
                resolved.display()
            ));
        }
        if ctx.forbidden.iter().any(|b| paths_overlap(resolved, b))
            || ctx
                .bind
                .masked
                .iter()
                .any(|m| **m != ctx.home && paths_overlap(resolved, m))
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

    fn resolve_auto_inherit_entries(
        &self,
        rels: &[&str],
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
            let Ok(resolved) = std::fs::symlink_metadata(&candidate)
                .and_then(|_| std::fs::canonicalize(&candidate))
            else {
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
            if !binds.iter().any(|(_, d)| d == &dest) {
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
        let mut binds = Vec::new();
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
                AUTO_INHERIT_HOME_DIRS,
                true,
                &check_ctx,
                &mut binds,
                skipped,
            );
            self.resolve_auto_inherit_entries(
                AUTO_INHERIT_HOME_FILES,
                false,
                &check_ctx,
                &mut binds,
                skipped,
            );
        }
        for raw in &self.config.inherit_host_paths {
            let resolved = canonical_dir_or_file(raw, "inherit host path")?;
            Self::check_host_inherit_target(&resolved, "inherit host path", &check_ctx)?;
            if let Ok(prosp) = prospective_canonical(raw)
                && prosp != resolved
                && prosp.starts_with(home)
                && prosp != home
            {
                Self::check_host_inherit_target(&prosp, "inherit host path", &check_ctx)?;
                if !binds.iter().any(|(_, d)| d == &prosp) {
                    binds.push((resolved.clone(), prosp));
                }
            }
            if !binds.iter().any(|(_, d)| d == &resolved) {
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
            let resolved = canonical_dir_or_file(&mount.path, "extra mount")?;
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
