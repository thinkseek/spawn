#![cfg(test)]

use super::{plan, view_in};
use spawn_core::port::ViewedLaunch;
use std::path::PathBuf;

#[test]
fn canonical_workspace_validation_rejects_invalid_and_overlapping_paths() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (mut view, workspace, engine_home) = view_in(&scratch);
    let canon_home = std::fs::canonicalize(&view.config.home).expect("home");
    for bad in [
        PathBuf::from("relative/ws"),
        PathBuf::from("/"),
        PathBuf::from("/ws/../other"),
        canon_home.join("ws"),
        PathBuf::from("/run/ws"),
        PathBuf::from("/tmp/ws"),
        view.config.private_dir.clone(),
    ] {
        view.config.canonical_workspace = Some(bad.clone());
        let err = plan(&view, &workspace, &engine_home).expect_err(&format!("{bad:?}"));
        assert!(err.contains("canonical workspace"), "{bad:?}: {err}");
    }
}

#[test]
fn whitelist_mode_masks_home_keeps_host_masks_and_refuses_home_binds() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (mut view, workspace, engine_home) = view_in(&scratch);
    view.config.home_isolation = super::HomeIsolation::Whitelist;
    let host_tmp = scratch.join("host-tmp");
    std::fs::create_dir_all(&host_tmp).expect("host tmp");
    view.config.host_tmpdir = Some(host_tmp.clone());

    let planned = plan(&view, &workspace, &engine_home).expect("whitelist plan");
    let canon_home = std::fs::canonicalize(&view.config.home).expect("home");
    let canon_host_tmp = std::fs::canonicalize(&host_tmp).expect("host tmp");
    assert!(
        planned
            .masks
            .contains(&super::Mask::Directory(canon_home.clone()))
    );
    assert!(
        planned
            .masks
            .contains(&super::Mask::Directory(canon_host_tmp))
    );
    // Nested ~/.ssh inside $HOME is pruned from emitted masks.
    let canon_ssh = std::fs::canonicalize(view.config.home.join(".ssh")).expect("ssh");
    assert!(!planned.masks.contains(&super::Mask::Directory(canon_ssh)));
    // Missing files inside $HOME are already covered by --tmpfs $HOME, not skipped.
    assert!(
        !planned
            .skipped
            .iter()
            .any(|(path, _)| path.starts_with(&view.config.home)),
        "{:?}",
        planned.skipped
    );

    // Workspace inside $HOME without canonical_workspace is refused.
    let ws_in_home = view.config.home.join("proj");
    std::fs::create_dir_all(&ws_in_home).expect("proj");
    let err = plan(&view, &ws_in_home, &engine_home).expect_err("ws in home");
    assert!(err.contains("overlaps"), "{err}");

    // With canonical_workspace=/workspace, ~/proj mounts outside $HOME cleanly.
    view.config.canonical_workspace = Some(PathBuf::from("/workspace"));
    let err_extra = {
        view.config.extra_mounts = vec![super::ExtraMount {
            path: view.config.home.join("extra"),
            writable: true,
        }];
        plan(&view, &workspace, &engine_home).expect_err("extra in home")
    };
    assert!(err_extra.contains("overlaps $HOME"), "{err_extra}");
    view.config.extra_mounts.clear();

    // Engine home == $HOME or inside ~/.ssh is refused even in whitelist mode.
    assert!(plan(&view, &workspace, &view.config.home).is_err());
    let missing_ssh = view.config.home.join(".ssh/sub");
    assert!(plan(&view, &workspace, &missing_ssh).is_err());
}

#[test]
fn canonical_workspace_rewrites_bind_chdir_pwd_and_exit_file() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (mut view, workspace, engine_home) = view_in(&scratch);
    view.config.canonical_workspace = Some(PathBuf::from("/workspace"));
    let canon_ws = std::fs::canonicalize(&workspace).expect("ws");
    let ef = workspace.join(".spawn/exit/exec_1");
    let planned = view
        .plan(&ViewedLaunch {
            engine: "agy",
            workspace: &workspace.display().to_string(),
            engine_home: &engine_home.display().to_string(),
            worker_id: Some("agent_1"),
            exit_file: Some(&ef.display().to_string()),
        })
        .expect("plan");
    let ws_src = canon_ws.display().to_string();
    assert!(
        planned
            .words
            .windows(3)
            .any(|w| w == ["--bind", ws_src.as_str(), "/workspace"])
    );
    assert!(
        !planned
            .words
            .windows(3)
            .any(|w| w == ["--bind", ws_src.as_str(), ws_src.as_str()])
    );
    assert!(
        planned
            .words
            .windows(2)
            .any(|w| w == ["--chdir", "/workspace"])
    );
    assert!(
        planned
            .words
            .windows(3)
            .any(|w| w == ["--setenv", "SPAWN_WORKSPACE", "/workspace"])
    );
    assert!(planned.words.windows(3).any(|w| w
        == [
            "--setenv",
            "SPAWN_SANDBOX_CANONICAL_WORKSPACE",
            "/workspace"
        ]));
    assert!(
        planned
            .words
            .windows(3)
            .any(|w| w == ["--setenv", "PWD", "/workspace"])
    );
    assert!(planned.words.windows(3).any(|w| w
        == [
            "--setenv",
            "SPAWN_EXIT_FILE",
            "/workspace/.spawn/exit/exec_1"
        ]));
    assert!(
        !planned.words.iter().any(|w| w == "--unshare-net"),
        "host netns must stay shared: {:?}",
        planned.words
    );

    view.config.home_isolation = super::HomeIsolation::Whitelist;
    let whitelist_plan = view
        .plan(&ViewedLaunch {
            engine: "agy",
            workspace: &workspace.display().to_string(),
            engine_home: &engine_home.display().to_string(),
            worker_id: Some("agent_1"),
            exit_file: Some(&ef.display().to_string()),
        })
        .expect("whitelist plan");
    assert!(
        !whitelist_plan.words.iter().any(|w| w == "--unshare-net"),
        "host netns must stay shared in whitelist mode"
    );
}
