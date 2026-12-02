#![allow(missing_docs)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use spawn_sandbox::{
    BwrapBackend, MicroVmBackend, MicroVmConfig, MountSpec, NetworkPolicy, ResourceLimits,
    RootfsMode, SandboxBackend, SandboxError, SandboxProfile, UserNamespacePolicy, VmHypervisor,
    is_generic_token_env, is_mandatory_secret_env, normalize_abs_path,
    validate_approved_toolchain_path, validate_host_home,
};

/// A real temporary zero-byte regular file with mode `0o444`, removed (and
/// its parent scratch directory) on drop. The mode is restored to writable
/// before removal so the Drop cleanup cannot fail on a read-only file.
struct TempMaskFile {
    path: PathBuf,
    dir: PathBuf,
}

impl TempMaskFile {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let ordinal = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("n252-p2-mask-{}-{ordinal}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create mask scratch dir");
        let path = dir.join("empty-0444");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create empty mask file");
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
            .expect("chmod 0444 mask file");
        Self { path, dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempMaskFile {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// Index of the first `argv` window equal to `[flag, value]`.
fn pair_index(argv: &[String], flag: &str, value: &str) -> Option<usize> {
    argv.windows(2).position(|w| w[0] == flag && w[1] == value)
}

/// Index of the first `argv` window equal to `[flag, a, b]`.
fn triple_index(argv: &[String], flag: &str, a: &str, b: &str) -> Option<usize> {
    argv.windows(3)
        .position(|w| w[0] == flag && w[1] == a && w[2] == b)
}

fn gate_build_fixture() -> SandboxProfile {
    SandboxProfile::gate_build(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        Path::new("/home/owner/.cargo/registry"),
        Path::new("/home/owner/.rustup"),
        vec!["cargo".into(), "test".into(), "--workspace".into()],
    )
    .expect("gate build profile")
}

#[test]
fn gate_build_and_scenario_compile_deterministic_bwrap_plans() {
    let profile = gate_build_fixture();
    let backend = BwrapBackend::default();
    let plan = backend.plan(&profile).expect("gate build plan");
    assert_eq!(plan.program, Path::new("bwrap"));
    assert!(plan.argv.contains(&"--unshare-net".to_string()));
    assert!(plan.argv.contains(&"--unshare-user".to_string()));
    assert!(plan.argv.contains(&"--clearenv".to_string()));
    assert!(
        triple_index(
            &plan.argv,
            "--bind",
            "/tmp/gate/candidate",
            "/tmp/gate/candidate"
        )
        .is_some()
    );

    // P1-2: the host home is shielded with a tmpfs before the toolchain
    // read-only binds are stacked on top, and HOME is the private sandbox home.
    let shield =
        pair_index(&plan.argv, "--tmpfs", "/home/owner").expect("home tmpfs shield emitted");
    let rustup_bind = triple_index(
        &plan.argv,
        "--ro-bind",
        "/home/owner/.rustup",
        "/home/owner/.rustup",
    )
    .expect("rustup read-only bind emitted");
    let registry_bind = triple_index(
        &plan.argv,
        "--ro-bind",
        "/home/owner/.cargo/registry",
        "/tmp/cargo-home/registry",
    )
    .expect("cargo registry bind emitted");
    assert!(shield < rustup_bind, "home shield must precede rustup bind");
    assert!(
        shield < registry_bind,
        "home shield must precede registry bind"
    );
    assert_eq!(
        triple_index(&plan.argv, "--setenv", "HOME", "/tmp/spawn-home"),
        Some(
            plan.argv
                .windows(3)
                .position(|w| w == ["--setenv", "HOME", "/tmp/spawn-home"])
                .unwrap()
        )
    );

    // Scenario with PG unix socket + cgroups v2 delegation (objective 029).
    let scenario = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        Some(Path::new("/run/pg-gate/.s.PGSQL.55432")),
        Some("spawn-029".to_string()),
        vec!["sh".into(), "rsi/scenarios/029.sh".into()],
    )
    .expect("gate scenario profile");
    let s_plan = backend.plan(&scenario).expect("scenario plan");
    assert_eq!(s_plan.program, Path::new("systemd-run"));
    // P1-6: the long `--property=K=V` form is always used (never `-p=K=V`).
    assert!(
        s_plan.argv.contains(&"--property=Delegate=yes".to_string()),
        "expected --property=Delegate=yes in {:?}",
        s_plan.argv
    );
    assert!(
        !s_plan.argv.iter().any(|a| a.starts_with("-p=")),
        "short -p= properties must not be emitted: {:?}",
        s_plan.argv
    );
    assert_eq!(
        triple_index(
            &s_plan.argv,
            "--ro-bind",
            "/run/pg-gate/.s.PGSQL.55432",
            "/run/pg-gate/.s.PGSQL.55432"
        ),
        Some(
            s_plan
                .argv
                .windows(3)
                .position(|w| w
                    == [
                        "--ro-bind",
                        "/run/pg-gate/.s.PGSQL.55432",
                        "/run/pg-gate/.s.PGSQL.55432"
                    ])
                .unwrap()
        )
    );
    // The PG socket bind is stacked after the home shield.
    let s_shield = pair_index(&s_plan.argv, "--tmpfs", "/home/owner").unwrap();
    let pg_bind = triple_index(
        &s_plan.argv,
        "--ro-bind",
        "/run/pg-gate/.s.PGSQL.55432",
        "/run/pg-gate/.s.PGSQL.55432",
    )
    .unwrap();
    assert!(s_shield < pg_bind);
    // No notes-only enforcement claims survive the fail-closed contract.
    assert!(s_plan.notes.is_empty());
}

#[test]
fn sandbox_blocks_secret_env_writable_root_and_dev_null_mask() {
    let mut bad_env = gate_build_fixture();
    bad_env
        .env
        .vars
        .insert("SPAWN_DATABASE_URL".into(), "postgres://secret".into());
    let backend = BwrapBackend::default();
    assert!(matches!(
        backend.plan(&bad_env),
        Err(SandboxError::SecretEnvLeak { .. })
    ));

    let mut bad_root = gate_build_fixture();
    bad_root.mounts.push(MountSpec::RwBind {
        src: PathBuf::from("/"),
        dst: PathBuf::from("/"),
    });
    let err = backend
        .plan(&bad_root)
        .expect_err("writable root bind must be refused");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");

    // P2-3: the engine fixture uses the codex engine id (the retired sibling
    // engine branding is absent from this crate's contract).
    let engine = SandboxProfile::engine_view(
        "codex",
        Path::new("/tmp/ws/worker"),
        &[PathBuf::from("/home/owner/.claude")],
        &[(
            PathBuf::from("/dev/null"),
            PathBuf::from("/home/owner/.pgpass"),
        )],
        vec!["codex".into()],
    );
    let err = backend
        .plan(&engine)
        .expect_err("/dev/null mask source must be refused");
    match err {
        SandboxError::InvalidPath { path, reason } => {
            assert!(path.contains("/dev/null"), "path={path} reason={reason}");
            assert!(reason.contains("0444") || reason.contains("regular"));
        }
        other => panic!("expected InvalidPath, got {other:?}"),
    }
}

#[test]
fn microvm_backend_fails_closed_but_builds_correct_firecracker_bundle() {
    let mut profile = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        None,
        None,
        vec!["/bin/sh".into(), "-c".into(), "echo ok".into()],
    )
    .expect("scenario profile");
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
            vsock_uds_path: PathBuf::from("/tmp/n252-p2-fc/vsock.sock"),
        },
    };
    assert_eq!(fc.name(), "firecracker");

    // P1-7: planning never returns an executable-but-unmaterialized argv.
    let plan_err = fc
        .plan(&profile)
        .expect_err("Firecracker plan must fail closed");
    assert!(
        matches!(plan_err, SandboxError::UnsupportedOnHost(_)),
        "{plan_err:?}"
    );

    // The config bundle itself is correct and tested.
    let bundle: spawn_sandbox::FirecrackerConfigBundle = fc
        .build_firecracker_config(&profile)
        .expect("firecracker config bundle");
    assert_eq!(
        bundle.config_path,
        PathBuf::from("/tmp/spawn-gate-scenario.vm.json")
    );
    assert_eq!(bundle.guest_command, vec!["/bin/sh", "-c", "echo ok"]);
    assert_eq!(bundle.config["machine-config"]["vcpu_count"], 2);
    assert!(
        bundle.config["boot-source"]["boot_args"]
            .as_str()
            .unwrap()
            .contains("spawn.net=vsock-relay")
    );
    // Corrected vsock block carries the host UDS path.
    assert_eq!(bundle.config["vsock"]["vsock_id"], "1");
    assert_eq!(bundle.config["vsock"]["guest_cid"], 10);
    assert_eq!(
        bundle.config["vsock"]["uds_path"],
        "/tmp/n252-p2-fc/vsock.sock"
    );
    // The bogus top-level command key is gone; the command rides the bundle.
    assert!(
        bundle.config.get("command").is_none(),
        "Firecracker config must not carry a top-level command: {}",
        bundle.config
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
    assert_eq!(vz.name(), "apple-vz");
    let vz_err = vz
        .plan(&profile)
        .expect_err("Apple VZ plan must fail closed");
    assert!(
        matches!(vz_err, SandboxError::UnsupportedOnHost(_)),
        "{vz_err:?}"
    );

    // Invalid hypervisor config still surfaces as a validation error.
    let bad = MicroVmBackend {
        config: MicroVmConfig {
            vcpus: 0,
            ..fc.config.clone()
        },
    };
    assert!(matches!(
        bad.build_firecracker_config(&profile),
        Err(SandboxError::InvalidLimits(_))
    ));
}

#[test]
fn probe_profile_carries_no_chdir_and_unset_vars_compile() {
    let mut probe = SandboxProfile::probe_profile(Path::new("/tmp/view-priv"));
    probe.env.unset_vars.push("CODEX_HOME".to_string());
    let plan = BwrapBackend::default().plan(&probe).expect("probe plan");
    assert_eq!(plan.program, Path::new("bwrap"));
    assert!(
        plan.argv
            .windows(2)
            .any(|w| w == ["--unsetenv", "CODEX_HOME"])
    );
    assert_eq!(
        triple_index(&plan.argv, "--bind", "/tmp/view-priv", "/tmp/view-priv"),
        Some(
            plan.argv
                .windows(3)
                .position(|w| w == ["--bind", "/tmp/view-priv", "/tmp/view-priv"])
                .unwrap()
        )
    );
    // P2-2: the probe profile has no workdir, so no `--chdir` is emitted.
    assert!(
        !plan.argv.contains(&"--chdir".to_string()),
        "probe argv must not contain --chdir: {:?}",
        plan.argv
    );
    assert_eq!(plan.argv.last().map(String::as_str), Some("/bin/true"));
    assert_eq!(plan.workdir, None);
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

// ---------------------------------------------------------------------------
// P1-1: controls the bwrap planner cannot enforce must fail closed, one test
// per requested flag dimension.
// ---------------------------------------------------------------------------

fn plan_probe_with(
    mutate: impl FnOnce(&mut SandboxProfile),
) -> Result<spawn_sandbox::ExecutionPlan, SandboxError> {
    let mut profile = SandboxProfile::probe_profile(Path::new("/tmp/n252-p2-iso-probe"));
    mutate(&mut profile);
    BwrapBackend::default().plan(&profile)
}

#[test]
fn p1_1_rejects_landlock_enabled() {
    let err = plan_probe_with(|p| p.isolation.landlock.enabled = true)
        .expect_err("landlock must be unsupported by the bwrap planner");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
}

#[test]
fn p1_1_rejects_any_non_disabled_seccomp_profile() {
    for profile in [
        spawn_sandbox::SeccompProfile::DefaultBuild,
        spawn_sandbox::SeccompProfile::StrictScenario,
    ] {
        let err = plan_probe_with(|p| p.isolation.seccomp = profile)
            .expect_err("non-disabled seccomp must be unsupported");
        assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
    }
    // Disabled seccomp is the compatible default and plans successfully.
    assert!(
        plan_probe_with(|p| p.isolation.seccomp = spawn_sandbox::SeccompProfile::Disabled).is_ok()
    );
}

#[test]
fn p1_1_rejects_host_socket_masking() {
    let err = plan_probe_with(|p| p.isolation.socket_mask.mask_host_sockets = true)
        .expect_err("socket masking must be unsupported as a notes-only flag");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
}

#[test]
fn p1_1_rejects_undumpable() {
    let err = plan_probe_with(|p| p.isolation.undumpable = true)
        .expect_err("undumpable must be unsupported by the bwrap planner");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
}

#[test]
fn p1_1_rejects_host_loopback_relay_network_mode() {
    let err = plan_probe_with(|p| p.isolation.network = NetworkPolicy::HostLoopbackRelayOnly)
        .expect_err("HostLoopbackRelayOnly must be unsupported by the bwrap planner");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
}

// ---------------------------------------------------------------------------
// P1-2: host home shield + explicit approved toolchain paths.
// ---------------------------------------------------------------------------

#[test]
fn p1_2_home_tmpfs_shield_precedes_approved_toolchain_binds() {
    let root = std::env::temp_dir().join(format!(
        "n252-p2-home-test-{}-{}",
        std::process::id(),
        std::sync::atomic::AtomicU64::new(0).fetch_add(1, Ordering::Relaxed)
    ));
    let host_home = root.join("home");
    let tree = root.join("candidate");
    let approved_extra = host_home.join("toolchain-bin");
    let rustup = host_home.join(".rustup");
    let registry = host_home.join(".cargo").join("registry");
    for dir in [&host_home, &tree, &approved_extra, &rustup, &registry] {
        std::fs::create_dir_all(dir).expect("create fixture dir");
    }

    let profile = SandboxProfile::gate_build(
        &tree,
        &host_home,
        std::slice::from_ref(&approved_extra),
        &registry,
        &rustup,
        vec!["cargo".into(), "test".into()],
    )
    .expect("gate build with home shield");
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("plan with shield + approved binds");

    let home_word = host_home.to_string_lossy().into_owned();
    let shield =
        pair_index(&plan.argv, "--tmpfs", &home_word).expect("tmpfs shield over host home");
    let extra_bind = triple_index(
        &plan.argv,
        "--ro-bind",
        &approved_extra.to_string_lossy(),
        &approved_extra.to_string_lossy(),
    )
    .expect("approved extra toolchain bind");
    let rustup_bind = triple_index(
        &plan.argv,
        "--ro-bind",
        &rustup.to_string_lossy(),
        &rustup.to_string_lossy(),
    )
    .expect("approved rustup bind");
    assert!(shield < extra_bind);
    assert!(shield < rustup_bind);
    assert_eq!(
        triple_index(&plan.argv, "--setenv", "HOME", "/tmp/spawn-home"),
        Some(
            plan.argv
                .windows(3)
                .position(|w| w == ["--setenv", "HOME", "/tmp/spawn-home"])
                .unwrap()
        )
    );

    // Scenario constructor applies the same shield contract.
    let scenario = SandboxProfile::gate_scenario(
        &tree,
        &host_home,
        std::slice::from_ref(&approved_extra),
        None,
        None,
        vec!["sh".into()],
    )
    .expect("scenario with home shield");
    let s_plan = BwrapBackend::default()
        .plan(&scenario)
        .expect("scenario plan");
    assert!(pair_index(&s_plan.argv, "--tmpfs", &home_word).is_some());
    assert!(
        triple_index(
            &s_plan.argv,
            "--ro-bind",
            &approved_extra.to_string_lossy(),
            &approved_extra.to_string_lossy()
        )
        .is_some()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_2_rejects_invalid_host_home_and_secret_approved_paths() {
    let tree = Path::new("/tmp/gate/candidate");
    let cmd = vec!["cargo".into()];

    // host_home == `/` is forbidden (shielding root hides the whole host).
    let err = SandboxProfile::gate_build(
        tree,
        Path::new("/"),
        &[],
        Path::new("/home/u/.cargo/registry"),
        Path::new("/home/u/.rustup"),
        cmd.clone(),
    )
    .expect_err("root host home must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }));

    // Relative host home.
    let err =
        SandboxProfile::gate_scenario(tree, Path::new("home/u"), &[], None, None, cmd.clone())
            .expect_err("relative host home must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }));

    // `..` in an approved path.
    let err = SandboxProfile::gate_build(
        tree,
        Path::new("/home/u"),
        &[PathBuf::from("/home/u/../etc/toolchain")],
        Path::new("/home/u/.cargo/registry"),
        Path::new("/home/u/.rustup"),
        cmd.clone(),
    )
    .expect_err("parent-dir approved path must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }));

    // Known secret store components are never approvable.
    for secret in [
        PathBuf::from("/home/u/.ssh"),
        PathBuf::from("/home/u/.aws"),
        PathBuf::from("/home/u/.kube"),
        PathBuf::from("/home/u/.claude"),
        PathBuf::from("/home/u/.codex"),
        PathBuf::from("/home/u/.gnupg"),
    ] {
        let err = validate_approved_toolchain_path(&secret, Path::new("/home/u"))
            .expect_err("secret store must not be approved");
        assert!(
            matches!(err, SandboxError::InvalidPath { .. }),
            "{secret:?}"
        );
    }
    // `.config/gh` is not itself denylisted, but a credential file name is.
    let cred = PathBuf::from("/home/u/toolchain/credentials");
    assert!(validate_approved_toolchain_path(&cred, Path::new("/home/u")).is_err());

    // Approving the shield root itself is rejected.
    assert!(validate_approved_toolchain_path(Path::new("/home/u"), Path::new("/home/u")).is_err());

    // Direct normalizer contract.
    assert_eq!(
        normalize_abs_path(Path::new("//")).unwrap(),
        PathBuf::from("/")
    );
    assert_eq!(
        normalize_abs_path(Path::new("/home/u/./.rustup")).unwrap(),
        PathBuf::from("/home/u/.rustup")
    );
    assert_eq!(
        normalize_abs_path(Path::new("/home/u//.rustup/")).unwrap(),
        PathBuf::from("/home/u/.rustup")
    );
    assert!(normalize_abs_path(Path::new("/home/u/../etc")).is_err());
    assert!(normalize_abs_path(Path::new("relative/path")).is_err());
    assert!(normalize_abs_path(Path::new("")).is_err());
    assert!(validate_host_home(Path::new("/")).is_err());
    assert_eq!(
        validate_host_home(Path::new("/home/u/./")).unwrap(),
        PathBuf::from("/home/u")
    );
}

// ---------------------------------------------------------------------------
// P1-3: lexical normalization on mount destinations + strict MaskFile checks.
// ---------------------------------------------------------------------------

#[test]
fn p1_3_normalizes_mount_destinations_and_refuses_writable_root_spellings() {
    let mut args = Vec::new();
    spawn_sandbox::emit_mount_args(
        &[MountSpec::RwBind {
            src: PathBuf::from("/tmp/ws"),
            dst: PathBuf::from("//"),
        }],
        &mut args,
    )
    .expect_err("RwBind dst `//` normalizes to `/` and must be refused");

    for dst in ["/.", "/./", "/./."] {
        let mut args = Vec::new();
        let err = spawn_sandbox::emit_mount_args(
            &[MountSpec::RwBind {
                src: PathBuf::from("/tmp/ws"),
                dst: PathBuf::from(dst),
            }],
            &mut args,
        )
        .expect_err("writable root spelling must be refused");
        assert!(matches!(err, SandboxError::InvalidPath { .. }), "{dst}");
    }

    // Read-only root bind with a redundant spelling normalizes to `/` and is
    // allowed (the root mirror baseline).
    let mut args = Vec::new();
    spawn_sandbox::emit_mount_args(
        &[MountSpec::RoBind {
            src: PathBuf::from("/"),
            dst: PathBuf::from("//"),
        }],
        &mut args,
    )
    .expect("read-only root bind is allowed");
    assert_eq!(args, vec!["--ro-bind", "/", "/"]);
}

#[test]
fn p1_3_mask_file_accepts_real_0444_empty_regular_file() {
    let mask = TempMaskFile::new();
    let rendered = spawn_sandbox::bwrap::validate_empty_mask_file(mask.path())
        .expect("real 0444 empty file passes strict MaskFile validation");
    assert_eq!(rendered, mask.path().to_string_lossy());

    let engine = SandboxProfile::engine_view(
        "codex",
        Path::new("/tmp/ws/worker"),
        &[],
        &[(
            mask.path().to_path_buf(),
            PathBuf::from("/home/owner/.secret"),
        )],
        vec!["codex".into()],
    );
    let plan = BwrapBackend::default()
        .plan(&engine)
        .expect("engine plan with real mask file");
    assert_eq!(
        triple_index(
            &plan.argv,
            "--ro-bind",
            &mask.path().to_string_lossy(),
            "/home/owner/.secret"
        ),
        Some(
            plan.argv
                .windows(3)
                .position(|w| {
                    w[0] == "--ro-bind"
                        && w[1] == mask.path().to_string_lossy()
                        && w[2] == "/home/owner/.secret"
                })
                .unwrap()
        )
    );
}

#[test]
fn p1_3_mask_file_rejects_dev_null_symlink_dir_nonempty_and_writable() {
    // /dev/null is a character device and explicitly named.
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(Path::new("/dev/null")),
        Err(SandboxError::InvalidPath { .. })
    ));

    // Missing file.
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(Path::new("/tmp/n252-p2-no-such-mask-file")),
        Err(SandboxError::InvalidPath { .. })
    ));

    let scratch = std::env::temp_dir().join(format!(
        "n252-p2-mask-neg-{}-{}",
        std::process::id(),
        std::sync::atomic::AtomicU64::new(0).fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&scratch).unwrap();

    // Directory.
    let dir = scratch.join("a-dir");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&dir),
        Err(SandboxError::InvalidPath { .. })
    ));

    // Non-empty regular file (default 0644 but has bytes).
    let nonempty = scratch.join("nonempty");
    std::fs::write(&nonempty, b"not empty").unwrap();
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&nonempty),
        Err(SandboxError::InvalidPath { .. })
    ));

    // Empty but writable (0644).
    let writable = scratch.join("writable-empty");
    std::fs::File::create(&writable).unwrap();
    std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&writable),
        Err(SandboxError::InvalidPath { .. })
    ));

    // Symlink to a sound 0444 empty file: symlink_metadata must reject it.
    let sound = TempMaskFile::new();
    let link = scratch.join("mask-link");
    std::os::unix::fs::symlink(sound.path(), &link).unwrap();
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&link),
        Err(SandboxError::InvalidPath { .. })
    ));

    // FIFO (non-regular file type).
    let fifo = scratch.join("mask-fifo");
    let mkfifo = std::process::Command::new("mkfifo").arg(&fifo).status();
    if let Ok(status) = mkfifo
        && status.success()
    {
        assert!(matches!(
            spawn_sandbox::bwrap::validate_empty_mask_file(&fifo),
            Err(SandboxError::InvalidPath { .. })
        ));
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

// ---------------------------------------------------------------------------
// P1-4: mandatory secret rules are un-bypassable; generic TOKEN is tiered.
// ---------------------------------------------------------------------------

#[test]
fn p1_4_mandatory_secret_keys_cannot_be_allowlisted() {
    let mandatory = [
        "DATABASE_URL",
        "SPAWN_DATABASE_URL",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "SPAWN_RELAY_API_KEY",
        "MY_APP_SECRET",
        "SPAWN_VIEWER_SECRET",
        "DB_PASSWORD",
        "PGPASSWORD",
    ];
    for key in mandatory {
        assert!(is_mandatory_secret_env(key), "{key} must be mandatory");
        let mut profile = gate_build_fixture();
        profile
            .env
            .vars
            .insert(key.to_string(), "super-secret-value".into());
        // Even an explicit safe-key entry cannot override the mandatory tier.
        profile.env.explicit_safe_keys.insert(key.to_string());
        let err = BwrapBackend::default()
            .plan(&profile)
            .expect_err(&format!("{key} must be blocked even when allow-listed"));
        match err {
            SandboxError::SecretEnvLeak { key: leaked } => assert_eq!(leaked, key),
            other => panic!("expected SecretEnvLeak for {key}, got {other:?}"),
        }
    }
}

#[test]
fn p1_4_generic_token_is_denied_by_default_but_allowlistable() {
    assert!(is_generic_token_env("GITHUB_TOKEN"));
    assert!(!is_mandatory_secret_env("GITHUB_TOKEN"));
    assert!(is_generic_token_env("SPAWN_SERVE_TOKEN"));

    let mut denied = gate_build_fixture();
    denied
        .env
        .vars
        .insert("GITHUB_TOKEN".into(), "not-a-secret-label".into());
    assert!(matches!(
        BwrapBackend::default().plan(&denied),
        Err(SandboxError::SecretEnvLeak { key }) if key == "GITHUB_TOKEN"
    ));

    let mut allowed = gate_build_fixture();
    allowed
        .env
        .vars
        .insert("GITHUB_TOKEN".into(), "public-ci-label".into());
    allowed.env.explicit_safe_keys.insert("GITHUB_TOKEN".into());
    let plan = BwrapBackend::default()
        .plan(&allowed)
        .expect("explicitly allow-listed generic token is permitted");
    assert!(plan.argv.iter().any(|a| a == "public-ci-label"));

    // SPAWN_SERVE_TOKEN is token-shaped: default-deny, explicit override works
    // (the mandatory list is the un-bypassable tier named by the R1 finding).
    let mut serve = gate_build_fixture();
    serve
        .env
        .vars
        .insert("SPAWN_SERVE_TOKEN".into(), "label".into());
    assert!(BwrapBackend::default().plan(&serve).is_err());
    serve
        .env
        .explicit_safe_keys
        .insert("SPAWN_SERVE_TOKEN".into());
    assert!(BwrapBackend::default().plan(&serve).is_ok());
}

// ---------------------------------------------------------------------------
// P2-1 / P1-6: exact CPU percent, full systemd properties, slice, and the
// systemd_scope=false fail-closed gate.
// ---------------------------------------------------------------------------

fn limits_profile() -> SandboxProfile {
    let mut profile = gate_build_fixture();
    profile.limits = ResourceLimits {
        memory_max_bytes: Some(2_000_000_000),
        cpu_quota_us: Some((500, 100_000)),
        pids_max: Some(128),
        nofile_limit: Some(65_536),
        wall_timeout_secs: Some(300),
        delegate_cgroup_subtree: None,
        cgroup_slice: Some("spawn-gate.slice".to_string()),
    };
    profile
}

#[test]
fn p2_1_systemd_wrap_emits_exact_cpu_and_all_properties_and_slice() {
    let profile = limits_profile();
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("limited profile plans through systemd scope");
    assert_eq!(plan.program, Path::new("systemd-run"));
    for expected in [
        "--slice=spawn-gate.slice",
        "--property=MemoryMax=2000000000",
        "--property=CPUQuota=0.5%",
        "--property=CPUQuotaPeriodSec=100000us",
        "--property=TasksMax=128",
        "--property=LimitNOFILE=65536",
        "--property=RuntimeMaxSec=300",
    ] {
        assert!(
            plan.argv.contains(&expected.to_string()),
            "missing {expected} in {:?}",
            plan.argv
        );
    }
    assert!(!plan.argv.iter().any(|a| a.starts_with("-p=")));
    let cgroup = plan.cgroup.expect("cgroup plan");
    assert_eq!(cgroup.slice.as_deref(), Some("spawn-gate.slice"));
}

#[test]
fn p2_1_sub_one_percent_cpu_is_not_rounded_up_to_one_percent() {
    let mut profile = gate_build_fixture();
    profile.limits.cpu_quota_us = Some((1, 1_000));
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("sub-percent cpu profile");
    assert!(
        plan.argv.contains(&"--property=CPUQuota=0.1%".to_string()),
        "exact 0.1% expected: {:?}",
        plan.argv
    );
    assert!(
        plan.argv
            .contains(&"--property=CPUQuotaPeriodSec=1000us".to_string())
    );
    assert!(!plan.argv.contains(&"--property=CPUQuota=1%".to_string()));
}

#[test]
fn p2_1_direct_bwrap_with_any_limit_fails_closed() {
    let profile = limits_profile();
    let direct = BwrapBackend {
        bwrap_program: PathBuf::from("bwrap"),
        systemd_run_program: PathBuf::from("systemd-run"),
        systemd_scope: false,
    };
    let err = direct
        .plan(&profile)
        .expect_err("limits without systemd scope must be rejected");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");

    // A slice alone is a limit field too.
    let mut slice_only = gate_build_fixture();
    slice_only.limits.cgroup_slice = Some("spawn-gate.slice".into());
    assert!(direct.plan(&slice_only).is_err());

    // The same direct backend with no limits plans plain bwrap successfully.
    let probe = SandboxProfile::probe_profile(Path::new("/tmp/n252-p2-direct"));
    let planned = direct.plan(&probe).expect("direct bwrap without limits");
    assert_eq!(planned.program, Path::new("bwrap"));
    assert!(planned.cgroup.is_none());

    // has_any_limit covers every field.
    assert!(!ResourceLimits::default().has_any_limit());
    assert!(
        ResourceLimits {
            memory_max_bytes: Some(1),
            ..Default::default()
        }
        .has_any_limit()
    );
    assert!(
        ResourceLimits {
            cpu_quota_us: Some((1, 1)),
            ..Default::default()
        }
        .has_any_limit()
    );
    assert!(
        ResourceLimits {
            pids_max: Some(1),
            ..Default::default()
        }
        .has_any_limit()
    );
    assert!(
        ResourceLimits {
            nofile_limit: Some(1),
            ..Default::default()
        }
        .has_any_limit()
    );
    assert!(
        ResourceLimits {
            wall_timeout_secs: Some(1),
            ..Default::default()
        }
        .has_any_limit()
    );
    assert!(
        ResourceLimits {
            delegate_cgroup_subtree: Some("s".into()),
            ..Default::default()
        }
        .has_any_limit()
    );
    assert!(
        ResourceLimits {
            cgroup_slice: Some("s.slice".into()),
            ..Default::default()
        }
        .has_any_limit()
    );
}

#[test]
fn p2_1_invalid_slice_name_is_rejected() {
    let mut profile = gate_build_fixture();
    profile.limits.cgroup_slice = Some("user/foo.slice".into());
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("slice with path separator must be invalid");
    assert!(matches!(err, SandboxError::InvalidLimits(_)), "{err:?}");
}
