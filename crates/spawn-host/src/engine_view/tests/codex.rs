#![cfg(test)]

use super::{BwrapView, EnginePaths, ViewConfig, ViewEngine, view_in};
use spawn_core::port::ViewedLaunch;
use std::path::{Path, PathBuf};

fn setup_codex_isolation_fixture(scratch: &Path) -> (BwrapView, PathBuf, Vec<PathBuf>) {
    let (mut view, workspace, _) = view_in(scratch);
    let xdg_state = scratch.join("xdg-state");
    view.config.xdg_state_home = Some(xdg_state.clone());
    let dirs = vec![
        view.config.home.join(".claude"),
        view.config.home.join(".local/state/spawn/claude-config"),
        xdg_state.join("spawn/claude-config"),
        view.config.home.join(".gemini"),
        view.config.home.join(".config/antigravity"),
        view.config.home.join(".hermes"),
    ];
    std::fs::create_dir_all(view.config.home.join(".codex")).expect("mkdir codex");
    for dir in &dirs {
        std::fs::create_dir_all(dir).expect("mkdir sibling");
    }
    (view, workspace, dirs)
}

#[test]
fn codex_home_is_allowed_for_codex_only_and_isolated_from_other_engines() {
    let scratch = crate::Scratch::new("spawn-view-codex-isolation");
    let (mut view, workspace, forbidden_for_codex) = setup_codex_isolation_fixture(&scratch);
    let codex_home = view.config.home.join(".codex");
    let canon = |p: &Path| std::fs::canonicalize(p).expect("canon");
    let canon_codex = canon(&codex_home);
    let canon_codex_str = canon_codex.display().to_string();
    let ws = workspace.display().to_string();
    let codex_str = codex_home.display().to_string();

    for isolation in [
        super::HomeIsolation::Blacklist,
        super::HomeIsolation::Whitelist,
    ] {
        view.config.home_isolation = isolation;
        let codex_plan = view
            .plan(&ViewedLaunch {
                engine: "codex",
                workspace: &ws,
                engine_home: &codex_str,
                worker_id: Some("codex-w1"),
                exit_file: None,
            })
            .expect("codex plan for ~/.codex");
        assert!(
            codex_plan
                .words
                .windows(3)
                .any(|w| { w == ["--bind", canon_codex_str.as_str(), canon_codex_str.as_str()] }),
            "codex should get writable bind for ~/.codex: {:?}",
            codex_plan.words
        );
        for other_dir in &forbidden_for_codex {
            if isolation == super::HomeIsolation::Blacklist {
                assert!(
                    !codex_plan
                        .masks
                        .contains(&super::Mask::Directory(canon_codex.clone()))
                );
                assert!(
                    codex_plan
                        .masks
                        .contains(&super::Mask::Directory(canon(other_dir))),
                    "expected {} masked in codex blacklist plan",
                    other_dir.display()
                );
            }
            let err = view
                .plan(&ViewedLaunch {
                    engine: "codex",
                    workspace: &ws,
                    engine_home: &other_dir.display().to_string(),
                    worker_id: None,
                    exit_file: None,
                })
                .expect_err("codex must refuse other engine home");
            assert!(err.contains("overlaps"), "{err}");
        }
        for other in ["claude", "agy"] {
            let err = view
                .plan(&ViewedLaunch {
                    engine: other,
                    workspace: &ws,
                    engine_home: &codex_str,
                    worker_id: None,
                    exit_file: None,
                })
                .expect_err("non-codex engine must refuse ~/.codex");
            assert!(err.contains("overlaps"), "{other}: {err}");
        }
    }
}

#[test]
fn non_codex_engines_and_custom_codex_home_mask_default_codex_dir() {
    let scratch = crate::Scratch::new("spawn-view-codex-masking");
    let (view, workspace, forbidden_for_codex) = setup_codex_isolation_fixture(&scratch);
    let canon_codex = std::fs::canonicalize(view.config.home.join(".codex")).expect("canon");
    let ws = workspace.display().to_string();
    for (engine, home_dir) in [
        ("claude", forbidden_for_codex[1].as_path()),
        (
            "agy",
            view.config.home.join(".gemini/antigravity-cli").as_path(),
        ),
        ("codex", scratch.join("custom-codex").as_path()),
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
                .contains(&super::Mask::Directory(canon_codex.clone())),
            "{engine} should mask ~/.codex: {:?}",
            plan.masks
        );
    }
}

#[test]
fn codex_data_dir_program_and_secret_candidates_are_configured_and_validated() {
    let scratch = crate::Scratch::new("spawn-view-codex-cfg");
    let bin_dir = scratch.join("bin");
    let codex_bin = bin_dir.join("codex-bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    std::fs::write(&codex_bin, "#!/bin/sh\nexit 0\n").expect("write bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&codex_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
    let cfg = ViewConfig::from_env(&|key| match key {
        "HOME" => Some("/home/u".to_string()),
        "SPAWN_CODEX_PROGRAM" => Some(codex_bin.display().to_string()),
        "SPAWN_CODEX_DATA_DIR" => Some("/data01/codex/".to_string()),
        _ => None,
    });
    assert_eq!(
        cfg.engines.program(ViewEngine::Codex),
        Some(codex_bin.as_path())
    );
    assert_eq!(
        cfg.engines.data_dir(ViewEngine::Codex),
        Some(Path::new("/data01/codex"))
    );
    assert!(super::is_secret_candidate(Path::new(
        "/home/u/.codex/auth.json"
    )));
    assert!(super::is_secret_candidate(Path::new("/opt/tmp/auth.json")));

    let mut bad_rel = cfg.clone();
    bad_rel.engines.codex = Some(EnginePaths::Data(PathBuf::from("relative/codex")));
    assert!(super::validate_config_for(&bad_rel).is_err());

    let mut bad_whitelist = cfg;
    bad_whitelist.home_isolation = super::HomeIsolation::Whitelist;
    bad_whitelist.engines.codex = Some(EnginePaths::Data(PathBuf::from("/home/u/codex-data")));
    let err = super::validate_config_for(&bad_whitelist).expect_err("whitelist overlap");
    assert!(err.contains("SPAWN_CODEX_DATA_DIR"), "{err}");
}
