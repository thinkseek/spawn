#![cfg(test)]

use super::{
    AgyBrain, AgyDataDir, AgyWorkerHome, EnginePaths, EngineViews, ViewConfig, ViewEngine, lookup,
};
use std::path::{Path, PathBuf};

#[test]
fn engine_views_adt_covers_all_variants() {
    let scratch = crate::Scratch::new("spawn-view-engine-views-adt");
    let bin_dir = scratch.join("bin");
    let agy_bin = bin_dir.join("agy");
    let claude_bin = bin_dir.join("claude");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    for bin in [&agy_bin, &claude_bin] {
        std::fs::write(bin, "#!/bin/sh\nexit 0\n").expect("write bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }

    // Empty (None, None) is unrepresentable in EnginePaths / EngineViews.
    assert_eq!(EnginePaths::<PathBuf>::from_parts(None, None), None);
    for id in ["agy", "claude", "codex", "gemini"] {
        let parsed = ViewEngine::parse(id).expect("known engine");
        assert_eq!(parsed.id(), id);
    }
    assert_eq!(ViewEngine::parse("unknown"), None);

    // Isolation flags without SPAWN_AGY_DATA_DIR do not create a vacuous entry.
    let bare = ViewConfig::from_env(&lookup(&[
        ("HOME", "/home/u"),
        ("PATH", ""),
        ("SPAWN_AGY_ISOLATE_WORKERS", "1"),
        ("SPAWN_AGY_ISOLATE_BRAIN", "1"),
    ]));
    assert_eq!(bare.engines, EngineViews::default());
    assert!(!bare.engines.isolates_workers(ViewEngine::Agy));
    assert!(!bare.engines.isolates_agy_brain());

    // Program-only, Data-only (bare PathBuf for claude/codex), and Both variants round-trip.
    let mut cfg = ViewConfig::from_env(&|key| match key {
        "HOME" => Some("/home/u".to_string()),
        "PATH" => Some(bin_dir.display().to_string()),
        "SPAWN_AGY_DATA_DIR" => Some("/data01/agy".to_string()),
        "SPAWN_AGY_ISOLATE_BRAIN" => Some("1".to_string()),
        "SPAWN_CODEX_DATA_DIR" => Some("/data01/codex".to_string()),
        "SPAWN_GEMINI_DATA_DIR" => Some("/data01/gemini".to_string()),
        _ => None,
    });
    assert_eq!(
        cfg.engines.agy,
        Some(EnginePaths::Both {
            program: agy_bin.clone(),
            data: AgyDataDir {
                root: PathBuf::from("/data01/agy"),
                home: AgyWorkerHome::PerWorker,
                brain: AgyBrain::PerWorker,
            },
        })
    );
    assert_eq!(
        cfg.engines.claude,
        Some(EnginePaths::Program(claude_bin.clone()))
    );
    assert_eq!(
        cfg.engines.codex,
        Some(EnginePaths::Data(PathBuf::from("/data01/codex")))
    );
    assert_eq!(
        cfg.engines.gemini,
        Some(EnginePaths::Data(PathBuf::from("/data01/gemini")))
    );

    cfg.engines.disable_agy_brain_isolation();
    assert!(!cfg.engines.isolates_agy_brain());
    assert!(cfg.engines.isolates_workers(ViewEngine::Agy));

    let dirs: Vec<(ViewEngine, &Path)> = cfg.engines.data_dirs().collect();
    assert_eq!(
        dirs,
        vec![
            (ViewEngine::Agy, Path::new("/data01/agy")),
            (ViewEngine::Codex, Path::new("/data01/codex")),
            (ViewEngine::Gemini, Path::new("/data01/gemini")),
        ]
    );
}

#[test]
fn agy_data_dir_env_parses_all_four_home_and_brain_layouts() {
    for (workers_val, brain_val, expect_home, expect_brain) in [
        ("1", "0", AgyWorkerHome::PerWorker, AgyBrain::Shared),
        ("1", "1", AgyWorkerHome::PerWorker, AgyBrain::PerWorker),
        ("0", "0", AgyWorkerHome::Host, AgyBrain::Shared),
        ("0", "true", AgyWorkerHome::Host, AgyBrain::PerWorker),
    ] {
        let parsed = ViewConfig::from_env(&|key| match key {
            "HOME" => Some("/home/u".to_string()),
            "PATH" => Some(String::new()),
            "SPAWN_AGY_DATA_DIR" => Some("/data01/agy".to_string()),
            "SPAWN_AGY_ISOLATE_WORKERS" => Some(workers_val.to_string()),
            "SPAWN_AGY_ISOLATE_BRAIN" => Some(brain_val.to_string()),
            _ => None,
        });
        assert_eq!(
            parsed.engines.agy_data(),
            Some(&AgyDataDir {
                root: PathBuf::from("/data01/agy"),
                home: expect_home,
                brain: expect_brain,
            })
        );
        assert_eq!(
            parsed.engines.isolates_workers(ViewEngine::Agy),
            expect_home == AgyWorkerHome::PerWorker
        );
        assert_eq!(
            parsed.engines.isolates_agy_brain(),
            expect_brain == AgyBrain::PerWorker
        );
    }
}
