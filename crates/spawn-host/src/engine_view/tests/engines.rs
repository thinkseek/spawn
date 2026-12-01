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

#[test]
fn bwrap_view_converts_into_unified_sandbox_profile_for_bwrap_and_microvm() {
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::{
        BwrapBackend, IsolationPolicy, LandlockPolicy, LandlockRule, MicroVmBackend, MicroVmConfig,
        NetworkPolicy, ResourceLimits, RootfsMode, SandboxBackend, SeccompProfile,
        UserNamespacePolicy, VmHypervisor,
    };

    let scratch = crate::Scratch::new("spawn-view-to-sandbox-profile");
    let (view, workspace, agy_home) = super::view_in(&scratch);
    let profile = view
        .to_sandbox_profile(
            &ViewedLaunch {
                engine: "agy",
                workspace: &workspace.display().to_string(),
                engine_home: &agy_home.display().to_string(),
                worker_id: Some("w-sandbox"),
                exit_file: None,
            },
            vec!["agy".to_string(), "--version".to_string()],
            IsolationPolicy {
                unshare_pid: true,
                die_with_parent: true,
                userns: UserNamespacePolicy::Disabled,
                network: NetworkPolicy::HostLoopbackRelayOnly,
                landlock: LandlockPolicy {
                    enabled: true,
                    rules: vec![LandlockRule::PathReadWrite(workspace.clone())],
                },
                seccomp: SeccompProfile::StrictScenario,
                ..IsolationPolicy::default()
            },
            ResourceLimits {
                memory_max_bytes: Some(2 * 1024 * 1024 * 1024),
                pids_max: Some(128),
                ..ResourceLimits::default()
            },
        )
        .expect("profile conversion");

    let bwrap_plan = BwrapBackend::default()
        .plan(&profile)
        .expect("bwrap plan from engine_view profile");
    assert_eq!(bwrap_plan.program, Path::new("systemd-run"));
    assert!(
        bwrap_plan
            .notes
            .iter()
            .any(|n| n.contains("landlock: 1 rule(s) configured"))
    );
    assert!(bwrap_plan.notes.iter().any(|n| n.contains("seccomp:")));

    let vm_plan = MicroVmBackend {
        config: MicroVmConfig {
            hypervisor: VmHypervisor::Firecracker,
            launcher: PathBuf::from("/usr/local/bin/firecracker"),
            kernel_image: PathBuf::from("/var/lib/spawn/vmlinux"),
            rootfs_image: PathBuf::from("/var/lib/spawn/rootfs.ext4"),
            snapshot_dir: None,
            rootfs_mode: RootfsMode::ReadOnlyWithCowOverlay,
            vcpus: 2,
            mem_mib: 2048,
            vsock_cid: 22,
        },
    }
    .plan(&profile)
    .expect("microvm plan from engine_view profile");
    assert!(vm_plan.argv.contains(&"--no-api".to_string()));
}
