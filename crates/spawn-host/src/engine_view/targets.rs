//! The targets a launch's view masks, resolved now, and the engine homes
//! a writable bind is checked against.

use std::path::{Path, PathBuf};

use super::bwrap::BwrapView;
use super::engines::ViewEngine;
use super::layout::{ENGINE_HOMES, HOME_DIRECTORIES, HOME_FILES};
use super::paths::{Resolved, prospective_canonical, resolve};
use super::policy::{HomeIsolation, HostInheritMode};

impl BwrapView {
    /// Every target resolved now: the directories and the regular files to
    /// mask, and what was skipped and why. All of them, a target inside
    /// another masked directory included: the writable binds are checked
    /// against every one ([`BwrapView::refuse_binds_for`]), and only the words
    /// leave the nested ones out ([`prune_nested`]).
    pub(super) fn targets_for(
        &self,
        engine: Option<ViewEngine>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<(PathBuf, String)>) {
        let home =
            std::fs::canonicalize(&self.config.home).unwrap_or_else(|_| self.config.home.clone());
        let mut skipped = Vec::new();
        let mut directories: Vec<PathBuf> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        if self.config.home_isolation == HomeIsolation::Whitelist {
            match resolve(&self.config.home) {
                Ok(Resolved::Directory(path)) if path != Path::new("/") => {
                    directories.push(path);
                }
                Ok(Resolved::Directory(_)) => {
                    skipped.push((
                        self.config.home.clone(),
                        "holds the user's home".to_string(),
                    ));
                }
                Ok(Resolved::File(path)) => {
                    skipped.push((
                        self.config.home.clone(),
                        format!("is a file ({})", path.display()),
                    ));
                }
                Err(why) => skipped.push((self.config.home.clone(), why)),
            }
        }
        let targets = self
            .config
            .directory_targets()
            .into_iter()
            .chain(self.config.file_targets());
        for target in targets {
            match resolve(&target) {
                Ok(Resolved::Directory(path))
                    if match self.config.home_isolation {
                        HomeIsolation::Blacklist => home.starts_with(&path),
                        HomeIsolation::Whitelist => home.starts_with(&path) && path != home,
                    } =>
                {
                    skipped.push((target, "holds the user's home".to_string()));
                }
                Ok(Resolved::Directory(path)) => {
                    if !directories.contains(&path) {
                        directories.push(path);
                    }
                }
                Ok(Resolved::File(path)) => {
                    if !files.contains(&path) {
                        files.push(path);
                    }
                }
                Err(why)
                    if self.config.home_isolation == HomeIsolation::Whitelist
                        && why == "missing"
                        && prospective_canonical(&target)
                            .is_ok_and(|path| path.starts_with(&home)) => {}
                Err(why) => skipped.push((target, why)),
            }
        }
        if self.config.inherit_host == HostInheritMode::Auto
            && self.config.home_isolation == HomeIsolation::Blacklist
            && engine != Some(ViewEngine::Claude)
        {
            for rel in [".cargo/credentials", ".cargo/credentials.toml"] {
                let candidate = self.config.home.join(rel);
                if let Ok(Resolved::File(path)) = resolve(&candidate)
                    && !files.contains(&path)
                {
                    files.push(path);
                }
            }
        }
        (directories, files, skipped)
    }

    fn canonical_claude_homes(&self) -> Vec<PathBuf> {
        self.config
            .claude_config_targets()
            .into_iter()
            .filter_map(|dir| {
                std::fs::canonicalize(&dir)
                    .ok()
                    .or_else(|| prospective_canonical(&dir).ok())
            })
            .collect()
    }

    fn canonical_codex_homes(&self) -> Vec<PathBuf> {
        self.config
            .below_home(".codex")
            .into_iter()
            .filter_map(|dir| {
                std::fs::canonicalize(&dir)
                    .ok()
                    .or_else(|| prospective_canonical(&dir).ok())
            })
            .collect()
    }

    fn canonical_gemini_homes(&self) -> Vec<PathBuf> {
        self.config
            .below_home(".gemini")
            .into_iter()
            .filter_map(|dir| {
                std::fs::canonicalize(&dir)
                    .ok()
                    .or_else(|| prospective_canonical(&dir).ok())
            })
            .collect()
    }

    pub(super) fn allowed_self_homes_for(&self, engine: Option<ViewEngine>) -> Vec<PathBuf> {
        match engine {
            Some(ViewEngine::Claude) => self.canonical_claude_homes(),
            Some(ViewEngine::Codex) => self.canonical_codex_homes(),
            Some(ViewEngine::Gemini) => self.canonical_gemini_homes(),
            Some(ViewEngine::Agy) | None => Vec::new(),
        }
    }

    pub(super) fn omit_self_engine_mask(
        &self,
        engine: Option<ViewEngine>,
        engine_home: &Path,
        directories: &mut Vec<PathBuf>,
    ) {
        if self.config.home_isolation != HomeIsolation::Blacklist {
            return;
        }
        let Some(engine) = engine else {
            return;
        };
        if self.config.engines.data_dir(engine).is_some() {
            return;
        }
        let allowed = self.allowed_self_homes_for(Some(engine));
        if allowed.iter().any(|dir| dir == engine_home) {
            directories.retain(|dir| dir != engine_home);
        }
    }

    pub(super) fn canonical_engine_homes_for(&self, engine: Option<ViewEngine>) -> Vec<PathBuf> {
        let mut homes: Vec<PathBuf> = ENGINE_HOMES
            .iter()
            .flat_map(|dir| self.config.below_home(dir))
            .filter_map(|dir| {
                std::fs::canonicalize(&dir)
                    .ok()
                    .or_else(|| prospective_canonical(&dir).ok())
            })
            .collect();
        if engine == Some(ViewEngine::Claude) {
            homes.extend(self.canonical_claude_homes());
        }
        homes
    }

    pub(super) fn forbidden_home_targets_for(&self, engine: Option<ViewEngine>) -> Vec<PathBuf> {
        let is_claude = engine == Some(ViewEngine::Claude);
        let mut paths = Vec::new();
        for dir in HOME_DIRECTORIES.iter().copied().filter(|dir| {
            !(ENGINE_HOMES.contains(dir)
                || (is_claude && (*dir == ".claude" || *dir == ".local/state/spawn/claude-config")))
        }) {
            paths.extend(self.config.below_home(dir));
        }
        paths.extend(self.config.below_home(".config/herdr"));
        paths.extend(self.config.below_home(".config/herdr-core"));
        paths.push(self.config.home.join(".local/state/herdr-core"));
        if let Some(state) = &self.config.xdg_state_home {
            paths.push(state.join("herdr-core"));
            paths.push(state.join("cc-socks"));
            if !is_claude {
                paths.push(state.join("spawn/claude-config"));
            }
        }
        paths.extend(HOME_FILES.iter().map(|file| self.config.home.join(file)));
        paths.extend(self.config.loop_dirs.iter().cloned());
        paths
            .into_iter()
            .filter_map(|path| {
                std::fs::canonicalize(&path)
                    .ok()
                    .or_else(|| prospective_canonical(&path).ok())
            })
            .collect()
    }
}

/// The masks the words carry: `directories` and `files` less every one
/// inside another masked directory, which goes with it.
pub(super) fn prune_nested(
    directories: &[PathBuf],
    files: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let inside_other = |path: &Path, all: &[PathBuf]| {
        all.iter()
            .any(|dir| dir.as_path() != path && path.starts_with(dir))
    };
    let kept: Vec<PathBuf> = directories
        .iter()
        .filter(|dir| !inside_other(dir, directories))
        .cloned()
        .collect();
    let files = files
        .iter()
        .filter(|file| !inside_other(file, &kept))
        .cloned()
        .collect();
    (kept, files)
}
