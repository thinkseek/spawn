#![cfg(test)]

use super::{EnginePaths, ViewConfig, ViewEngine, lookup, view_in};
use spawn_core::port::ViewedLaunch;
use std::path::{Path, PathBuf};

#[test]
fn from_env_and_secret_filters_handle_host_inherit_and_claude_fields() {
    let cfg = ViewConfig::from_env(&lookup(&[
        ("HOME", "/home/u"),
        ("SPAWN_SANDBOX_INHERIT_HOST", "auto"),
        (
            "SPAWN_SANDBOX_INHERIT_HOST_PATHS",
            "/opt/sdk,/home/u/.local/tools:",
        ),
        ("SPAWN_CLAUDE_DATA_DIR", "/data01/claude/"),
    ]));
    assert_eq!(cfg.inherit_host, super::HostInheritMode::Auto);
    assert_eq!(
        cfg.inherit_host_paths,
        vec![
            PathBuf::from("/opt/sdk"),
            PathBuf::from("/home/u/.local/tools"),
        ]
    );
    assert_eq!(
        cfg.engines.data_dir(ViewEngine::Claude),
        Some(Path::new("/data01/claude"))
    );

    assert!(super::gitconfig_has_no_inline_secrets(
        "[user]\n\tname = Ada\n\temail = ada@example.com\n[core]\n\tautocrlf = false\n"
    ));
    assert!(!super::gitconfig_has_no_inline_secrets(
        "[url \"https://user:ghp_tok@github.com/\"]\n\tinsteadOf = https://github.com/\n"
    ));
    assert!(!super::gitconfig_has_no_inline_secrets(
        "[http]\n\textraHeader = Authorization: basic abc\n"
    ));
    assert!(!super::gitconfig_has_no_inline_secrets(
        "[credential]\n\thelper = !sh -c 'echo password=xyz'\n"
    ));
}

#[test]
fn claude_home_allowed_for_claude_only_and_symlink_chain_bound() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = crate::Scratch::new("spawn-view-claude-unit");
    let (mut view, workspace, _) = view_in(&scratch);
    let claude_home = view.config.home.join(".claude");
    std::fs::create_dir_all(&claude_home).expect("claude home");
    let claude_dir_str = claude_home.display().to_string();

    // Still refused for agy.
    let refused_agy = view
        .plan(&ViewedLaunch {
            engine: "agy",
            workspace: &workspace.display().to_string(),
            engine_home: &claude_dir_str,
            worker_id: None,
            exit_file: None,
        })
        .expect_err("agy must refuse .claude");
    assert!(refused_agy.contains("overlaps"), "{refused_agy}");

    // Allowed for claude, plus intermediate symlink hops inside $HOME are bound.
    let real_bin = view.config.home.join(".local/opt/node/lib/claude.exe");
    let link_bin = view.config.home.join(".local/opt/node/bin/claude");
    let entry_dir = scratch.join("toolchain");
    let entry_bin = entry_dir.join("claude");
    std::fs::create_dir_all(real_bin.parent().unwrap()).expect("real parent");
    std::fs::create_dir_all(link_bin.parent().unwrap()).expect("link parent");
    std::fs::create_dir_all(&entry_dir).expect("entry dir");
    std::fs::write(&real_bin, "#!/bin/sh\necho ok\n").expect("real");
    std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::os::unix::fs::symlink("../lib/claude.exe", &link_bin).expect("sym1");
    std::os::unix::fs::symlink(&link_bin, &entry_bin).expect("sym2");

    view.config.home_isolation = super::HomeIsolation::Whitelist;
    view.config.canonical_workspace = Some(PathBuf::from("/workspace"));
    view.config.engines.claude = Some(EnginePaths::Program(entry_bin));
    let planned = view
        .plan(&ViewedLaunch {
            engine: "claude",
            workspace: &workspace.display().to_string(),
            engine_home: &claude_dir_str,
            worker_id: Some("w1"),
            exit_file: None,
        })
        .expect("claude plan");
    let canon_real = std::fs::canonicalize(&real_bin)
        .expect("canon real")
        .display()
        .to_string();
    let canon_link_parent = std::fs::canonicalize(link_bin.parent().unwrap()).unwrap();
    let expected_link = canon_link_parent.join("claude").display().to_string();
    assert!(
        planned
            .words
            .windows(3)
            .any(|w| w == ["--ro-bind", canon_real.as_str(), canon_real.as_str()]),
        "{:?}",
        planned.words
    );
    assert!(
        planned
            .words
            .windows(3)
            .any(|w| w == ["--ro-bind", canon_real.as_str(), expected_link.as_str()]),
        "{:?}",
        planned.words
    );
}

#[test]
fn managed_claude_config_dirs_are_masked_from_agy_and_allowed_for_claude() {
    let scratch = crate::Scratch::new("spawn-view-managed-claude");
    let (mut view, workspace, _) = view_in(&scratch);
    let default_managed = view.config.home.join(".local/state/spawn/claude-config");
    let xdg_state = scratch.join("xdg-state");
    let xdg_managed = xdg_state.join("spawn/claude-config");
    std::fs::create_dir_all(&default_managed).expect("mkdir default managed");
    std::fs::create_dir_all(&xdg_managed).expect("mkdir xdg managed");
    view.config.xdg_state_home = Some(xdg_state);

    let agy_home = view.config.home.join(".gemini/antigravity-cli");
    let agy_plan = view
        .plan(&ViewedLaunch {
            engine: "agy",
            workspace: &workspace.display().to_string(),
            engine_home: &agy_home.display().to_string(),
            worker_id: Some("agy-w1"),
            exit_file: None,
        })
        .expect("agy plan");
    let canon_default = std::fs::canonicalize(&default_managed).expect("canon default");
    let canon_xdg = std::fs::canonicalize(&xdg_managed).expect("canon xdg");
    assert!(
        agy_plan
            .masks
            .contains(&super::Mask::Directory(canon_default.clone())),
        "{:?}",
        agy_plan.masks
    );
    assert!(
        agy_plan
            .masks
            .contains(&super::Mask::Directory(canon_xdg.clone())),
        "{:?}",
        agy_plan.masks
    );

    for target in [&default_managed, &xdg_managed] {
        let err = view
            .plan(&ViewedLaunch {
                engine: "agy",
                workspace: &workspace.display().to_string(),
                engine_home: &target.display().to_string(),
                worker_id: None,
                exit_file: None,
            })
            .expect_err("agy must refuse managed claude dir");
        assert!(err.contains("overlaps"), "{err}");

        let claude_plan = view
            .plan(&ViewedLaunch {
                engine: "claude",
                workspace: &workspace.display().to_string(),
                engine_home: &target.display().to_string(),
                worker_id: Some("claude-w1"),
                exit_file: None,
            })
            .expect("claude plan");
        let canon_target = std::fs::canonicalize(target).expect("canon target");
        assert!(
            !claude_plan
                .masks
                .contains(&super::Mask::Directory(canon_target)),
            "{:?}",
            claude_plan.masks
        );
    }

    // Also valid for claude when SPAWN_CLAUDE_SANDBOX=1 (claude data dir set).
    view.config.engines.claude = Some(EnginePaths::Data(scratch.join("claude-data")));
    let sandboxed_local = view
        .plan(&ViewedLaunch {
            engine: "claude",
            workspace: &workspace.display().to_string(),
            engine_home: &default_managed.display().to_string(),
            worker_id: Some("claude-w2"),
            exit_file: None,
        })
        .expect("sandboxed claude plan for default managed dir");
    assert!(
        sandboxed_local
            .masks
            .contains(&super::Mask::Directory(canon_default)),
        "{:?}",
        sandboxed_local.masks
    );
}

#[test]
fn managed_claude_masks_host_claude_cc_socks_and_scrubs_cross_engine_env() {
    let scratch = crate::Scratch::new("spawn-view-42-unit");
    let (mut view, workspace, agy_home) = view_in(&scratch);
    let host_claude = view.config.home.join(".claude");
    let managed = view.config.home.join(".local/state/spawn/claude-config");
    let cc_socks = view.config.home.join(".cc-socks");
    let codex_home = view.config.home.join(".codex");
    for dir in [&host_claude, &managed, &cc_socks, &codex_home] {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    view.config.host_directories = Vec::new();
    let ws = workspace.display().to_string();
    let plan_for = |engine: &str, engine_home: &Path, worker_id: &str| {
        view.plan(&ViewedLaunch {
            engine,
            workspace: &ws,
            engine_home: &engine_home.display().to_string(),
            worker_id: Some(worker_id),
            exit_file: None,
        })
        .expect(engine)
    };
    let has_pair =
        |plan: &super::Plan, a: &str, b: &str| plan.words.windows(2).any(|w| w == [a, b]);
    let canon = |p: &Path| std::fs::canonicalize(p).expect("canon");

    let claude_plan = plan_for("claude", &managed, "w-claude");
    assert!(
        claude_plan
            .masks
            .contains(&super::Mask::Directory(canon(&host_claude)))
    );
    assert!(
        claude_plan
            .masks
            .contains(&super::Mask::Directory(canon(&cc_socks)))
    );
    let managed_cc_socks = canon(&managed).join("cc-socks").display().to_string();
    assert!(has_pair(&claude_plan, "--tmpfs", managed_cc_socks.as_str()));
    assert!(has_pair(&claude_plan, "--unsetenv", "CODEX_HOME"));
    assert!(
        claude_plan
            .words
            .windows(3)
            .any(|w| w[0] == "--setenv" && w[1] == "XDG_RUNTIME_DIR")
    );

    let agy_plan = plan_for("agy", &agy_home, "w-agy");
    assert!(has_pair(&agy_plan, "--unsetenv", "CLAUDE_CONFIG_DIR"));
    assert!(has_pair(&agy_plan, "--unsetenv", "CODEX_HOME"));

    let codex_plan = plan_for("codex", &codex_home, "w-codex");
    assert!(has_pair(&codex_plan, "--unsetenv", "CLAUDE_CONFIG_DIR"));
    let canon_codex = canon(&codex_home).display().to_string();
    assert!(
        codex_plan
            .words
            .windows(3)
            .any(|w| w == ["--setenv", "CODEX_HOME", canon_codex.as_str()])
    );
}
