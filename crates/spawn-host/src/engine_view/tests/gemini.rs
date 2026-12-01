#![cfg(test)]

use super::{BwrapView, EnginePaths, ViewConfig, ViewEngine, view_in};
use spawn_core::port::ViewedLaunch;
use std::path::{Path, PathBuf};

fn setup_gemini_isolation_fixture(scratch: &Path) -> (BwrapView, PathBuf, Vec<PathBuf>) {
    let (mut view, workspace, agy_home) = view_in(scratch);
    let xdg_state = scratch.join("xdg-state");
    view.config.xdg_state_home = Some(xdg_state.clone());
    // Seed antigravity-cli oauth token inside ~/.gemini to ensure Gemini masks it.
    std::fs::write(agy_home.join("antigravity-oauth-token"), "agy-secret").expect("agy token");
    let dirs = vec![
        view.config.home.join(".claude"),
        view.config.home.join(".local/state/spawn/claude-config"),
        xdg_state.join("spawn/claude-config"),
        view.config.home.join(".codex"),
        view.config.home.join(".config/antigravity"),
        view.config.home.join(".hermes"),
    ];
    std::fs::create_dir_all(view.config.home.join(".gemini")).expect("mkdir gemini");
    for dir in &dirs {
        std::fs::create_dir_all(dir).expect("mkdir sibling");
    }
    (view, workspace, dirs)
}

#[test]
fn gemini_home_is_allowed_for_gemini_only_and_hides_nested_agy_secrets() {
    let scratch = crate::Scratch::new("spawn-view-gemini-isolation");
    let (mut view, workspace, forbidden_for_gemini) = setup_gemini_isolation_fixture(&scratch);
    let gemini_home = view.config.home.join(".gemini");
    let canon = |p: &Path| std::fs::canonicalize(p).expect("canon");
    let canon_gemini = canon(&gemini_home);
    let canon_gemini_str = canon_gemini.display().to_string();
    let agy_overlay = canon_gemini.join("antigravity-cli");
    let agy_overlay_str = agy_overlay.display().to_string();
    let ws = workspace.display().to_string();
    let gemini_str = gemini_home.display().to_string();

    for isolation in [
        super::HomeIsolation::Blacklist,
        super::HomeIsolation::Whitelist,
    ] {
        view.config.home_isolation = isolation;
        let gemini_plan = view
            .plan(&ViewedLaunch {
                engine: "gemini",
                workspace: &ws,
                engine_home: &gemini_str,
                worker_id: Some("gemini-w1"),
                exit_file: None,
            })
            .expect("gemini plan for ~/.gemini");
        assert!(
            gemini_plan.words.windows(3).any(|w| w
                == [
                    "--bind",
                    canon_gemini_str.as_str(),
                    canon_gemini_str.as_str()
                ]),
            "gemini should get writable bind for ~/.gemini: {:?}",
            gemini_plan.words
        );
        assert!(
            gemini_plan
                .words
                .windows(2)
                .any(|w| w == ["--tmpfs", agy_overlay_str.as_str()]),
            "gemini must overlay nested ~/.gemini/antigravity-cli with --tmpfs: {:?}",
            gemini_plan.words
        );
        assert!(
            gemini_plan
                .words
                .windows(2)
                .any(|w| w == ["--unsetenv", "CLAUDE_CONFIG_DIR"]),
            "gemini should scrub CLAUDE_CONFIG_DIR"
        );
        assert!(
            gemini_plan
                .words
                .windows(2)
                .any(|w| w == ["--unsetenv", "CODEX_HOME"]),
            "gemini should scrub CODEX_HOME"
        );
        assert!(
            gemini_plan
                .words
                .windows(3)
                .any(|w| w == ["--setenv", "GEMINI_CLI_HOME", canon_gemini_str.as_str()]),
            "gemini should set GEMINI_CLI_HOME"
        );
        if isolation == super::HomeIsolation::Blacklist {
            assert!(
                !gemini_plan
                    .masks
                    .contains(&super::Mask::Directory(canon_gemini.clone()))
            );
            for other_dir in &forbidden_for_gemini {
                assert!(
                    gemini_plan
                        .masks
                        .contains(&super::Mask::Directory(canon(other_dir))),
                    "expected {} masked in gemini blacklist plan",
                    other_dir.display()
                );
            }
        }
    }
}

#[test]
fn gemini_home_isolation_refuses_cross_engine_bindings() {
    let scratch = crate::Scratch::new("spawn-view-gemini-refusal");
    let (mut view, workspace, forbidden_for_gemini) = setup_gemini_isolation_fixture(&scratch);
    let gemini_str = view.config.home.join(".gemini").display().to_string();
    let ws = workspace.display().to_string();

    for isolation in [
        super::HomeIsolation::Blacklist,
        super::HomeIsolation::Whitelist,
    ] {
        view.config.home_isolation = isolation;
        for other_dir in &forbidden_for_gemini {
            let err = view
                .plan(&ViewedLaunch {
                    engine: "gemini",
                    workspace: &ws,
                    engine_home: &other_dir.display().to_string(),
                    worker_id: None,
                    exit_file: None,
                })
                .expect_err("gemini must refuse sibling engine home");
            assert!(err.contains("overlaps"), "{err}");
        }

        for other in ["claude", "codex", "agy"] {
            let err = view
                .plan(&ViewedLaunch {
                    engine: other,
                    workspace: &ws,
                    engine_home: &gemini_str,
                    worker_id: None,
                    exit_file: None,
                })
                .expect_err("non-gemini engine must refuse ~/.gemini");
            assert!(err.contains("overlaps"), "{other}: {err}");
        }
    }
}

#[test]
fn non_gemini_engines_and_custom_gemini_home_mask_default_gemini_dir() {
    let scratch = crate::Scratch::new("spawn-view-gemini-masking");
    let (view, workspace, forbidden_for_gemini) = setup_gemini_isolation_fixture(&scratch);
    let canon_gemini = std::fs::canonicalize(view.config.home.join(".gemini")).expect("canon");
    let ws = workspace.display().to_string();
    for (engine, home_dir) in [
        ("claude", forbidden_for_gemini[1].as_path()),
        ("codex", forbidden_for_gemini[3].as_path()),
        ("gemini", scratch.join("custom-gemini").as_path()),
    ] {
        let plan = view
            .plan(&ViewedLaunch {
                engine,
                workspace: &ws,
                engine_home: &home_dir.display().to_string(),
                worker_id: None,
                exit_file: None,
            })
            .expect("plan");
        assert!(
            plan.masks
                .contains(&super::Mask::Directory(canon_gemini.clone())),
            "{engine} should mask ~/.gemini: {:?}",
            plan.masks
        );
    }
}

#[test]
fn gemini_data_dir_program_and_secret_candidates_are_configured_and_validated() {
    let scratch = crate::Scratch::new("spawn-view-gemini-cfg");
    let bin_dir = scratch.join("bin");
    let gemini_bin = bin_dir.join("gemini-bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    std::fs::write(&gemini_bin, "#!/bin/sh\nexit 0\n").expect("write bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gemini_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
    let cfg = ViewConfig::from_env(&|key| match key {
        "HOME" => Some("/home/u".to_string()),
        "SPAWN_GEMINI_PROGRAM" => Some(gemini_bin.display().to_string()),
        "SPAWN_GEMINI_DATA_DIR" => Some("/data01/gemini/".to_string()),
        _ => None,
    });
    assert_eq!(
        cfg.engines.program(ViewEngine::Gemini),
        Some(gemini_bin.as_path())
    );
    assert_eq!(
        cfg.engines.data_dir(ViewEngine::Gemini),
        Some(Path::new("/data01/gemini"))
    );
    assert!(super::is_secret_candidate(Path::new(
        "/home/u/.gemini/oauth_creds.json"
    )));
    assert!(super::is_secret_candidate(Path::new(
        "/home/u/.gemini/google_accounts.json"
    )));

    let mut bad_rel = cfg.clone();
    bad_rel.engines.gemini = Some(EnginePaths::Data(PathBuf::from("relative/gemini")));
    assert!(super::validate_config_for(&bad_rel).is_err());

    let mut bad_whitelist = cfg;
    bad_whitelist.home_isolation = super::HomeIsolation::Whitelist;
    bad_whitelist.engines.gemini = Some(EnginePaths::Data(PathBuf::from("/home/u/gemini-data")));
    let err = super::validate_config_for(&bad_whitelist).expect_err("whitelist overlap");
    assert!(err.contains("SPAWN_GEMINI_DATA_DIR"), "{err}");
}
