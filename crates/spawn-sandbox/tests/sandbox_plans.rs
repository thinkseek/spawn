#![allow(missing_docs)]

use std::path::{Path, PathBuf};

use spawn_sandbox::{
    BwrapBackend, MicroVmBackend, MicroVmConfig, MountSpec, NetworkPolicy, ResourceLimits,
    RootfsMode, SandboxBackend, SandboxError, SandboxProfile, UserNamespacePolicy, VmHypervisor,
};

#[test]
fn gate_build_and_scenario_compile_deterministic_bwrap_plans() {
    let profile = SandboxProfile::gate_build(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner/.cargo/registry"),
        Path::new("/home/owner/.rustup"),
        vec!["cargo".into(), "test".into(), "--workspace".into()],
    );
    let backend = BwrapBackend::default();
    let plan = backend.plan(&profile).expect("gate build plan");
    assert_eq!(plan.program, Path::new("bwrap"));
    assert!(plan.argv.contains(&"--unshare-net".to_string()));
    assert!(plan.argv.contains(&"--unshare-user".to_string()));
    assert!(plan.argv.contains(&"--clearenv".to_string()));
    assert!(
        plan.argv
            .windows(3)
            .any(|w| w == ["--bind", "/tmp/gate/candidate", "/tmp/gate/candidate"])
    );

    // Scenario with PG unix socket + cgroups v2 delegation (objective 029).
    let scenario = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Some(Path::new("/run/pg-gate/.s.PGSQL.55432")),
        Some("spawn-029".to_string()),
        vec!["sh".into(), "rsi/scenarios/029.sh".into()],
    );
    let s_plan = backend.plan(&scenario).expect("scenario plan");
    assert_eq!(s_plan.program, Path::new("systemd-run"));
    assert!(s_plan.argv.contains(&"-p=Delegate=yes".to_string()));
    assert!(
        s_plan
            .notes
            .iter()
            .any(|n| n.contains("socket_mask: active (1 allowed socket(s))"))
    );
}

#[test]
fn sandbox_blocks_secret_env_writable_root_and_dev_null_mask() {
    let mut bad_env = SandboxProfile::gate_build(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner/.cargo/registry"),
        Path::new("/home/owner/.rustup"),
        vec!["cargo".into(), "check".into()],
    );
    bad_env
        .env
        .vars
        .insert("SPAWN_DATABASE_URL".into(), "postgres://secret".into());
    let backend = BwrapBackend::default();
    assert!(matches!(
        backend.plan(&bad_env),
        Err(SandboxError::SecretEnvLeak { .. })
    ));

    let mut bad_root = SandboxProfile::gate_build(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner/.cargo/registry"),
        Path::new("/home/owner/.rustup"),
        vec!["cargo".into(), "check".into()],
    );
    bad_root.mounts.push(MountSpec::RwBind {
        src: PathBuf::from("/"),
        dst: PathBuf::from("/"),
    });
    assert!(matches!(
        backend.plan(&bad_root),
        Err(SandboxError::InvalidPath { .. })
    ));

    let engine = SandboxProfile::engine_view(
        "gemini",
        Path::new("/tmp/ws/worker"),
        &[PathBuf::from("/home/owner/.claude")],
        &[(
            PathBuf::from("/dev/null"),
            PathBuf::from("/home/owner/.pgpass"),
        )],
        vec!["gemini".into()],
    );
    assert!(matches!(
        backend.plan(&engine),
        Err(SandboxError::InvalidPath { .. })
    ));
}

#[test]
fn microvm_backend_plans_firecracker_and_apple_vz() {
    let mut profile = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        None,
        None,
        vec!["/bin/sh".into(), "-c".into(), "echo ok".into()],
    );
    profile.isolation.userns = UserNamespacePolicy::Disabled;
    profile.isolation.network = NetworkPolicy::HostLoopbackRelayOnly;
    profile.limits = ResourceLimits {
        memory_max_bytes: Some(512 * 1024 * 1024),
        cpu_quota_us: Some((200_000, 100_000)),
        pids_max: Some(256),
        ..ResourceLimits::default()
    };

    let fc = MicroVmBackend {
        config: MicroVmConfig {
            hypervisor: VmHypervisor::Firecracker,
            launcher: PathBuf::from("/usr/local/bin/firecracker"),
            kernel_image: PathBuf::from("/var/lib/spawn/vmlinux"),
            rootfs_image: PathBuf::from("/var/lib/spawn/rootfs.ext4"),
            snapshot_dir: None,
            rootfs_mode: RootfsMode::ReadOnlyWithCowOverlay,
            vcpus: 2,
            mem_mib: 1024,
            vsock_cid: 10,
        },
    };
    let plan = fc.plan(&profile).expect("firecracker plan");
    assert_eq!(fc.name(), "firecracker");
    assert!(plan.argv.contains(&"--no-api".to_string()));
    let vm_cfg = fc.firecracker_machine_config(&profile).unwrap();
    assert_eq!(vm_cfg["machine-config"]["vcpu_count"], 2);
    assert!(
        vm_cfg["boot-source"]["boot_args"]
            .as_str()
            .unwrap()
            .contains("spawn.net=vsock-relay")
    );

    let vz = MicroVmBackend {
        config: MicroVmConfig {
            hypervisor: VmHypervisor::AppleVirtualization,
            launcher: PathBuf::from("/usr/local/bin/spawn-vz"),
            snapshot_dir: Some(PathBuf::from("/var/lib/spawn/snap")),
            rootfs_mode: RootfsMode::SnapshotRestore,
            ..fc.config.clone()
        },
    };
    let vz_plan = vz.plan(&profile).expect("apple vz plan");
    assert_eq!(vz.name(), "apple-vz");
    assert!(vz_plan.argv.contains(&"/bin/sh".to_string()));
}

#[test]
fn probe_profile_and_unset_vars_compile_clean_bwrap_args() {
    let mut probe = SandboxProfile::probe_profile(Path::new("/tmp/view-priv"));
    probe.env.unset_vars.push("CODEX_HOME".to_string());
    let plan = BwrapBackend::default().plan(&probe).expect("probe plan");
    assert_eq!(plan.program, Path::new("bwrap"));
    assert!(
        plan.argv
            .windows(2)
            .any(|w| w == ["--unsetenv", "CODEX_HOME"])
    );
    assert!(
        plan.argv
            .windows(3)
            .any(|w| w == ["--bind", "/tmp/view-priv", "/tmp/view-priv"])
    );
    assert_eq!(plan.argv.last().map(String::as_str), Some("/bin/true"));
}

#[test]
fn emit_mount_args_serializes_mirror_mount_variants() {
    let mounts = vec![
        MountSpec::Dir {
            dst: PathBuf::from("/data"),
        },
        MountSpec::Tmpfs {
            dst: PathBuf::from("/"),
            size_bytes: None,
        },
        MountSpec::RoBindTry {
            src: PathBuf::from("/usr"),
            dst: PathBuf::from("/usr"),
        },
        MountSpec::Symlink {
            target: "usr/bin".to_string(),
            link: PathBuf::from("/bin"),
        },
        MountSpec::RemountRo {
            dst: PathBuf::from("/"),
        },
    ];
    let mut args = Vec::new();
    spawn_sandbox::emit_mount_args(&mounts, &mut args).expect("emit mirror mounts");
    assert_eq!(
        args,
        vec![
            "--dir",
            "/data",
            "--tmpfs",
            "/",
            "--ro-bind-try",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--remount-ro",
            "/",
        ]
    );
}
