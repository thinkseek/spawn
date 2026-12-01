#![cfg(test)]

use super::secrets::is_secret_candidate;
use super::validate::validate_config_for;
use super::{
    AgyBrain, AgyDataDir, AgyWorkerHome, BwrapView, EnginePaths, EngineViews, ViewConfig,
    ViewEngine,
};
use super::{
    ExtraMount, HomeIsolation, HostInheritMode, Mask, Plan, gitconfig_has_no_inline_secrets,
    parse_extra_mounts,
};
use spawn_core::port::ViewedLaunch;
use std::path::{Path, PathBuf};

mod claude;
mod codex;
mod engines;
mod env;
mod gemini;
mod masks;
mod program;
mod whitelist;

/// A view over a made-up home in `scratch` (agy's home below the masked
/// `~/.gemini`, a `~/.ssh`, a workspace), never run: `plan` only
/// resolves paths, so these need no `bwrap`.
fn view_in(scratch: &Path) -> (BwrapView, PathBuf, PathBuf) {
    let home = scratch.join("home");
    let engine_home = home.join(".gemini/antigravity-cli");
    let workspace = scratch.join("ws");
    for dir in [&engine_home, &home.join(".ssh"), &workspace] {
        std::fs::create_dir_all(dir).expect("dir");
    }
    let runtime = scratch.join("run");
    std::fs::create_dir_all(&runtime).expect("run");
    let config = ViewConfig {
        home,
        xdg_config_home: None,
        xdg_state_home: None,
        runtime_dir: runtime.clone(),
        host_directories: Vec::new(),
        loop_dirs: Vec::new(),
        extra_files: Vec::new(),
        host_tmpdir: None,
        private_dir: runtime.join("spawn-engine-view-test"),
        canonical_workspace: None,
        home_isolation: super::HomeIsolation::Blacklist,
        extra_mounts: Vec::new(),
        inherit_host: super::HostInheritMode::Off,
        inherit_host_paths: Vec::new(),
        engines: EngineViews::default(),
        path_env: None,
        container_env: None,
    };
    let view = BwrapView {
        program: PathBuf::from("/usr/bin/bwrap"),
        config,
    };
    (view, workspace, engine_home)
}

fn plan(view: &BwrapView, workspace: &Path, engine_home: &Path) -> Result<super::Plan, String> {
    view.plan(&ViewedLaunch {
        engine: "agy",
        workspace: &workspace.display().to_string(),
        engine_home: &engine_home.display().to_string(),
        worker_id: None,
        exit_file: None,
    })
}

fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, value)| (*value).to_string())
    }
}
