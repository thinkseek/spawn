#![allow(missing_docs)]

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;

use spawn_sandbox::{
    BwrapBackend, MicroVmBackend, MicroVmConfig, MountSpec, NetworkPolicy, ResourceLimits,
    RootfsMode, SandboxBackend, SandboxError, SandboxProfile, UserNamespacePolicy, VmHypervisor,
    is_generic_token_env, is_mandatory_secret_env, normalize_abs_path,
    validate_approved_toolchain_path, validate_host_home, validate_pg_socket_path,
    validate_workspace_path,
};

/// Monotonic counter for unique R2 regression scratch directories.
static R2_SCRATCH_NEXT: AtomicU64 = AtomicU64::new(0);

/// Create and return a unique short-lived scratch directory under `/tmp` for
/// R2 filesystem regression fixtures.
fn r2_scratch(label: &str) -> PathBuf {
    let ordinal = R2_SCRATCH_NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "n252-p2-r2-{label}-{}-{ordinal}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create R2 scratch dir");
    dir
}

/// Assert an argv slice contains the exact native argument `expected`.
fn argv_has(argv: &[OsString], expected: &str) -> bool {
    argv.iter().any(|arg| arg == OsStr::new(expected))
}

/// Index of the first `argv` window equal to `[flag, value]`.
fn pair_index(argv: &[OsString], flag: &str, value: &str) -> Option<usize> {
    argv.windows(2)
        .position(|w| w[0] == OsStr::new(flag) && w[1] == OsStr::new(value))
}

/// Index of the first `argv` window equal to `[flag, a, b]`.
fn triple_index(argv: &[OsString], flag: &str, a: &str, b: &str) -> Option<usize> {
    argv.windows(3)
        .position(|w| w[0] == OsStr::new(flag) && w[1] == OsStr::new(a) && w[2] == OsStr::new(b))
}

/// Whether an argv window exactly equals the given UTF-8 words.
fn window_eq(window: &[OsString], expected: &[&str]) -> bool {
    window.len() == expected.len()
        && window
            .iter()
            .zip(expected)
            .all(|(arg, word)| arg == OsStr::new(word))
}

/// A real temporary zero-byte regular file with mode exactly `0o444`, removed
/// (and its parent scratch directory) on drop. The mode is restored to writable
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
    assert!(argv_has(&plan.argv, "--unshare-net"));
    assert!(argv_has(&plan.argv, "--unshare-user"));
    assert!(argv_has(&plan.argv, "--clearenv"));
    let tree_bind = triple_index(
        &plan.argv,
        "--bind",
        "/tmp/gate/candidate",
        "/tmp/gate/candidate",
    )
    .expect("workspace rw bind emitted");
    assert!(
        tree_bind > pair_index(&plan.argv, "--tmpfs", "/tmp").unwrap(),
        "workspace subdir bind must stack after the /tmp tmpfs shield"
    );

    // P1-2/R2: all four runtime-directory shields are emitted before the home
    // shield and every later sub-path bind. Order: /tmp, /var/tmp, /run,
    // /var/run, then the host home tmpfs.
    let tmp_shield = pair_index(&plan.argv, "--tmpfs", "/tmp").expect("/tmp shield");
    let var_tmp_shield = pair_index(&plan.argv, "--tmpfs", "/var/tmp").expect("/var/tmp shield");
    let run_shield = pair_index(&plan.argv, "--tmpfs", "/run").expect("/run shield");
    let var_run_shield = pair_index(&plan.argv, "--tmpfs", "/var/run").expect("/var/run shield");
    assert!(tmp_shield < var_tmp_shield);
    assert!(var_tmp_shield < run_shield);
    assert!(run_shield < var_run_shield);

    // P1-2: the host home is shielded with a tmpfs before the toolchain
    // read-only binds are stacked on top, and HOME is the private sandbox home.
    let shield =
        pair_index(&plan.argv, "--tmpfs", "/home/owner").expect("home tmpfs shield emitted");
    assert!(
        var_run_shield < shield,
        "runtime shields must precede the home shield"
    );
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
                .position(|w| window_eq(w, &["--setenv", "HOME", "/tmp/spawn-home"]))
                .unwrap()
        )
    );
}

#[test]
fn gate_scenario_stacks_runtime_shields_before_pg_socket_and_systemd() {
    let backend = BwrapBackend::default();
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
        argv_has(&s_plan.argv, "--property=Delegate=yes"),
        "expected --property=Delegate=yes in {:?}",
        s_plan.argv
    );
    assert!(
        !s_plan
            .argv
            .iter()
            .any(|a| a.as_encoded_bytes().starts_with(b"-p=")),
        "short -p= properties must not be emitted: {:?}",
        s_plan.argv
    );
    let pg_window = s_plan
        .argv
        .windows(3)
        .position(|w| {
            window_eq(
                w,
                &[
                    "--ro-bind",
                    "/run/pg-gate/.s.PGSQL.55432",
                    "/run/pg-gate/.s.PGSQL.55432",
                ],
            )
        })
        .expect("PG socket ro-bind window");
    assert_eq!(
        triple_index(
            &s_plan.argv,
            "--ro-bind",
            "/run/pg-gate/.s.PGSQL.55432",
            "/run/pg-gate/.s.PGSQL.55432"
        ),
        Some(pg_window)
    );
    // The PG socket bind is stacked after every runtime shield and the home
    // shield (the `/run` tmpfs hides all host sockets; this one file is
    // re-exposed afterwards).
    let s_run_shield = pair_index(&s_plan.argv, "--tmpfs", "/run").unwrap();
    let s_var_run_shield = pair_index(&s_plan.argv, "--tmpfs", "/var/run").unwrap();
    let s_shield = pair_index(&s_plan.argv, "--tmpfs", "/home/owner").unwrap();
    assert!(s_run_shield < s_var_run_shield);
    assert!(s_var_run_shield < s_shield);
    assert!(s_shield < pg_window);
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
            .any(|w| window_eq(w, &["--unsetenv", "CODEX_HOME"]))
    );
    assert_eq!(
        triple_index(&plan.argv, "--bind", "/tmp/view-priv", "/tmp/view-priv"),
        Some(
            plan.argv
                .windows(3)
                .position(|w| window_eq(w, &["--bind", "/tmp/view-priv", "/tmp/view-priv"]))
                .unwrap()
        )
    );
    // P2-2: the probe profile has no workdir, so no `--chdir` is emitted.
    assert!(
        !argv_has(&plan.argv, "--chdir"),
        "probe argv must not contain --chdir: {:?}",
        plan.argv
    );
    assert_eq!(
        plan.argv.last().map(OsString::as_os_str),
        Some(OsStr::new("/bin/true"))
    );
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
                .position(|w| window_eq(w, &["--setenv", "HOME", "/tmp/spawn-home"]))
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
    let normalized = spawn_sandbox::bwrap::validate_empty_mask_file(mask.path())
        .expect("real 0444 empty file passes strict MaskFile validation");
    assert_eq!(normalized, mask.path().to_path_buf());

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
    let mask_word = mask.path().to_string_lossy().into_owned();
    assert_eq!(
        triple_index(&plan.argv, "--ro-bind", &mask_word, "/home/owner/.secret"),
        Some(
            plan.argv
                .windows(3)
                .position(|w| { window_eq(w, &["--ro-bind", &mask_word, "/home/owner/.secret"]) })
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
        // R2 P1-4: the three named un-bypassable credential shapes.
        "AWS_SECRET_ACCESS_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "SPAWN_SERVE_TOKEN",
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

    // The mandatory classifier itself pins the exact R2 examples, including
    // the `*_SECRET_*` infix shape and the exact serve-token name.
    assert!(is_mandatory_secret_env("AWS_SECRET_ACCESS_KEY"));
    assert!(is_mandatory_secret_env("AWS_SECRET_SESSION_TOKEN"));
    assert!(is_mandatory_secret_env("ANTHROPIC_AUTH_TOKEN"));
    assert!(is_mandatory_secret_env("OPENAI_AUTH_TOKEN"));
    assert!(is_mandatory_secret_env("SPAWN_SERVE_TOKEN"));
    // A neutral trace label with the TOKEN substring is NOT mandatory.
    assert!(!is_mandatory_secret_env("BUILD_TRACE_TOKEN"));
}

#[test]
fn p1_4_generic_token_is_denied_by_default_but_allowlistable() {
    assert!(is_generic_token_env("GITHUB_TOKEN"));
    assert!(!is_mandatory_secret_env("GITHUB_TOKEN"));
    assert!(is_generic_token_env("SPAWN_SERVE_TOKEN"));
    // R2 P1-4: SPAWN_SERVE_TOKEN is now a MANDATORY credential name, so the
    // generic allowlist tier can no longer override it (covered exhaustively
    // in `p1_4_mandatory_secret_keys_cannot_be_allowlisted`).
    assert!(is_mandatory_secret_env("SPAWN_SERVE_TOKEN"));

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
    assert!(argv_has(&plan.argv, "public-ci-label"));

    // R2 P1-4: a neutral build-label token (`BUILD_TRACE_TOKEN`) is generic
    // (`*TOKEN*`) but NOT mandatory: default-deny, then an explicit safe-key
    // entry permits it and the value reaches the argv `--setenv` stream.
    assert!(is_generic_token_env("BUILD_TRACE_TOKEN"));
    assert!(!is_mandatory_secret_env("BUILD_TRACE_TOKEN"));
    let mut trace = gate_build_fixture();
    trace
        .env
        .vars
        .insert("BUILD_TRACE_TOKEN".into(), "build-trace-20261202".into());
    assert!(
        BwrapBackend::default().plan(&trace).is_err(),
        "generic BUILD_TRACE_TOKEN must be denied without an explicit safe key"
    );
    trace
        .env
        .explicit_safe_keys
        .insert("BUILD_TRACE_TOKEN".into());
    let trace_plan = BwrapBackend::default()
        .plan(&trace)
        .expect("allow-listed neutral BUILD_TRACE_TOKEN is permitted");
    assert!(argv_has(&trace_plan.argv, "BUILD_TRACE_TOKEN"));
    assert!(argv_has(&trace_plan.argv, "build-trace-20261202"));

    // The three R2 named mandatory keys stay blocked even with an explicit
    // safe-key entry on the SAME profile (defense-in-depth at plan level).
    for key in [
        "AWS_SECRET_ACCESS_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "SPAWN_SERVE_TOKEN",
    ] {
        let mut smuggled = gate_build_fixture();
        smuggled
            .env
            .vars
            .insert(key.to_string(), "credential-value".into());
        smuggled.env.explicit_safe_keys.insert(key.to_string());
        let err = BwrapBackend::default()
            .plan(&smuggled)
            .expect_err("mandatory key must ignore explicit_safe_keys");
        match err {
            SandboxError::SecretEnvLeak { key: leaked } => assert_eq!(leaked, key),
            other => panic!("{key} must be SecretEnvLeak, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// P2-1 / P1-6: exact CPU percent, full systemd properties, slice, and the
// systemd_scope=false fail-closed gate.
// ---------------------------------------------------------------------------

fn limits_profile() -> SandboxProfile {
    let mut profile = gate_build_fixture();
    profile.limits = ResourceLimits {
        memory_max_bytes: Some(2_000_000_000),
        // 5_000/100_000 = exactly 5.00% at 0.01% basis-point precision.
        cpu_quota_us: Some((5_000, 100_000)),
        pids_max: Some(128),
        // R2 P2-1: nofile_limit is intentionally absent here; BwrapBackend
        // fails closed UnsupportedOnHost whenever it is set (see
        // `p2_1_nofile_limit_fails_closed_even_with_systemd_scope`).
        nofile_limit: None,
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
        "--property=CPUQuota=5.00%",
        "--property=CPUQuotaPeriodSec=100000us",
        "--property=TasksMax=128",
        "--property=RuntimeMaxSec=300",
    ] {
        assert!(
            argv_has(&plan.argv, expected),
            "missing {expected} in {:?}",
            plan.argv
        );
    }
    assert!(
        !plan
            .argv
            .iter()
            .any(|a| a.as_encoded_bytes().starts_with(b"-p="))
    );
    // R2 P2-1: LimitNOFILE is never emitted for a scope (systemd-run rejects
    // the service-only property); the nofile field itself is rejected by the
    // backend before planning.
    assert!(
        !plan
            .argv
            .iter()
            .any(|a| a.to_string_lossy().contains("LimitNOFILE")),
        "LimitNOFILE must not appear in the scope argv: {:?}",
        plan.argv
    );
    let cgroup = plan.cgroup.expect("cgroup plan");
    assert_eq!(cgroup.slice.as_deref(), Some("spawn-gate.slice"));
}

#[test]
fn p2_1_nofile_limit_fails_closed_even_with_systemd_scope() {
    // The default backend has systemd_scope = true, but LimitNOFILE is a
    // .service property that `systemd-run --scope` rejects; the planner must
    // return UnsupportedOnHost rather than dropping or emitting it.
    let mut profile = gate_build_fixture();
    profile.limits.nofile_limit = Some(65_536);
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("nofile_limit must fail closed on the bwrap backend");
    assert!(
        matches!(err, SandboxError::UnsupportedOnHost(_)),
        "expected UnsupportedOnHost, got {err:?}"
    );

    // The direct (no-systemd) backend reports the same contract error.
    let direct = BwrapBackend {
        bwrap_program: PathBuf::from("bwrap"),
        systemd_run_program: PathBuf::from("systemd-run"),
        systemd_scope: false,
    };
    let err = direct
        .plan(&profile)
        .expect_err("nofile_limit must fail closed on direct bwrap too");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
}

#[test]
fn p2_2_cpu_quota_renders_exact_basis_point_percentages() {
    // The tightest valid sub-percent ratio in the enforced range:
    // quota=1_000us (1 ms) over period=1_000_000us (1 s) = 0.10%.
    let mut profile = gate_build_fixture();
    profile.limits.cpu_quota_us = Some((1_000, 1_000_000));
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("exact 0.10% cpu profile");
    assert!(
        argv_has(&plan.argv, "--property=CPUQuota=0.10%"),
        "exact two-decimal 0.10% expected: {:?}",
        plan.argv
    );
    assert!(argv_has(
        &plan.argv,
        "--property=CPUQuotaPeriodSec=1000000us"
    ));
    assert!(!argv_has(&plan.argv, "--property=CPUQuota=0.1%"));
    assert!(!argv_has(&plan.argv, "--property=CPUQuota=1%"));

    // A 12.34% ratio renders with exactly two decimals.
    let mut profile = gate_build_fixture();
    profile.limits.cpu_quota_us = Some((12_340, 100_000));
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("12.34% cpu profile");
    assert!(argv_has(&plan.argv, "--property=CPUQuota=12.34%"));
}

#[test]
fn p2_2_cpu_bandwidth_rejects_inexact_and_out_of_range_ratios_at_plan() {
    let cases: &[(u64, u64)] = &[
        // Fractional basis points: 12_345/100_000 = 12.345%.
        (12_345, 100_000),
        // Quota below the 1 ms floor.
        (250, 100_000),
        // Period below the 1 ms floor.
        (1_000, 500),
        // Period above the 1 s ceiling.
        (1_000, 2_000_000),
        // The old loose-test values are now invalid.
        (500, 100_000),
        (1, 1_000),
    ];
    for (quota, period) in cases {
        let mut profile = gate_build_fixture();
        profile.limits.cpu_quota_us = Some((*quota, *period));
        let err = BwrapBackend::default()
            .plan(&profile)
            .expect_err(&format!("cpu ({quota},{period}) must be rejected"));
        assert!(
            matches!(err, SandboxError::InvalidLimits(_)),
            "cpu ({quota},{period}) expected InvalidLimits, got {err:?}"
        );
    }

    // Boundary values are accepted and render exact percentages.
    for (quota, period, expected) in [
        (1_000, 1_000, "100.00%"),
        (1_000_000, 1_000_000, "100.00%"),
        (100_000, 100_000, "100.00%"),
        (50_000, 100_000, "50.00%"),
    ] {
        let mut profile = gate_build_fixture();
        profile.limits.cpu_quota_us = Some((quota, period));
        let plan = BwrapBackend::default()
            .plan(&profile)
            .unwrap_or_else(|error| panic!("boundary cpu ({quota},{period}) must plan: {error}"));
        assert!(
            argv_has(&plan.argv, &format!("--property=CPUQuota={expected}")),
            "expected CPUQuota={expected} for ({quota},{period}): {:?}",
            plan.argv
        );
    }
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

// ---------------------------------------------------------------------------
// R2 P1-1: home-shield path validation — ancestor paths, expanded credential
// denylist, real symlink aliases, and immediate-entry directory scans.
// ---------------------------------------------------------------------------

#[test]
fn r2_p1_1_rejects_ancestor_and_home_paths_for_both_mapped_validators() {
    let synthetic_home = Path::new("/home/owner");
    for forbidden in ["/", "/home", "/home/owner"] {
        let path = Path::new(forbidden);
        assert!(
            validate_workspace_path(path, synthetic_home).is_err(),
            "workspace {forbidden} must be rejected"
        );
        assert!(
            validate_approved_toolchain_path(path, synthetic_home).is_err(),
            "approved path {forbidden} must be rejected"
        );
    }

    // Real filesystem fixture: the scratch root is an ancestor of the real home.
    let root = r2_scratch("ancestor");
    let home = root.join("real-home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(validate_workspace_path(&root, &home).is_err());
    assert!(validate_approved_toolchain_path(&root, &home).is_err());
    // The home itself is never a valid mapped root.
    assert!(validate_workspace_path(&home, &home).is_err());
    assert!(validate_approved_toolchain_path(&home, &home).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_p1_1_expanded_credential_denylist_is_rejected_lexically() {
    let home = Path::new("/home/owner");
    let denied = [
        "/home/owner/.claude.json",
        "/home/owner/.git-credentials",
        "/home/owner/.pgpass",
        "/home/owner/.netrc",
        "/home/owner/.aws",
        "/home/owner/.aws/credentials",
        "/home/owner/.ssh",
        "/home/owner/.ssh/id_rsa",
        "/home/owner/.gnupg",
        "/home/owner/.kube",
        "/home/owner/.kube/config",
        "/home/owner/.docker",
        "/home/owner/.docker/config.json",
        "/home/owner/.npmrc",
        "/home/owner/.pypirc",
        "/home/owner/.cargo/credentials",
        "/home/owner/.cargo/credentials.toml",
        "/work/spawn.env",
        "/work/.env",
    ];
    for path in denied {
        let p = Path::new(path);
        assert!(
            validate_workspace_path(p, home).is_err(),
            "workspace credential path {path} must be rejected"
        );
        assert!(
            validate_approved_toolchain_path(p, home).is_err(),
            "approved credential path {path} must be rejected"
        );
    }

    // The established non-secret toolchain approvals keep working, including
    // the `/home/owner/.cargo/registry` contract with a synthetic missing home.
    let allowed = [
        "/opt/toolchains/rust",
        "/tmp/gate/candidate",
        "/work/repo",
        "/home/owner/.cargo/registry",
        "/home/owner/.cargo/registry/index",
        "/home/owner/.rustup",
    ];
    for path in allowed {
        let p = Path::new(path);
        assert!(
            validate_workspace_path(p, home).is_ok(),
            "benign path {path} must be accepted"
        );
        assert!(
            validate_approved_toolchain_path(p, home).is_ok(),
            "benign approved path {path} must be accepted"
        );
    }
}

#[test]
fn r2_p1_1_rejects_real_symlink_aliases_to_home_and_credential_stores() {
    let root = r2_scratch("symlink-alias");
    let home = root.join("real-home");
    std::fs::create_dir_all(&home).unwrap();

    // Alias of the host home itself: lexical checks pass (the alias name is
    // neutral), but canonical resolution equals the canonical home.
    let home_alias = root.join("home-alias");
    std::os::unix::fs::symlink(&home, &home_alias).unwrap();
    let err = validate_workspace_path(&home_alias, &home)
        .expect_err("symlink alias to host home must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
    assert!(
        validate_approved_toolchain_path(&home_alias, &home).is_err(),
        "approved alias to home must be rejected"
    );

    // Alias of a credential store inside the home: canonical path crosses
    // `.ssh`, which the canonical denylist catches.
    let ssh_store = home.join(".ssh");
    std::fs::create_dir_all(&ssh_store).unwrap();
    let ssh_alias = root.join("ssh-alias");
    std::os::unix::fs::symlink(&ssh_store, &ssh_alias).unwrap();
    let err = validate_workspace_path(&ssh_alias, &home)
        .expect_err("symlink alias to ~/.ssh must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");

    // A workspace directory that directly contains credential entries is
    // rejected by the immediate-entry scan; a clean sibling is accepted.
    let ws_bad = root.join("ws-with-secrets");
    std::fs::create_dir_all(ws_bad.join(".ssh")).unwrap();
    std::fs::write(ws_bad.join(".pgpass"), b"localhost:5432:user:pass").unwrap();
    let err = validate_workspace_path(&ws_bad, &home)
        .expect_err("directory containing .pgpass/.ssh must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");

    let ws_clean = root.join("ws-clean");
    std::fs::create_dir_all(&ws_clean).unwrap();
    std::fs::write(ws_clean.join("Cargo.toml"), b"[package]\nname='x'\n").unwrap();
    validate_workspace_path(&ws_clean, &home).expect("clean workspace directory accepted");

    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// R2 P1-2: pg_socket validation against runtime roots and socket file types.
// ---------------------------------------------------------------------------

#[test]
fn r2_p1_2_pg_socket_rejects_runtime_roots_and_non_socket_files() {
    // Whole runtime roots are rejected lexically (including the /var/run
    // spelling that is a symlink to /run on this host).
    for root in ["/run", "/var/run", "/tmp", "/var/tmp"] {
        let err = validate_pg_socket_path(Path::new(root))
            .expect_err(&format!("runtime root {root} must be rejected"));
        assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
    }

    // A synthetic not-yet-created socket path is accepted at plan time.
    validate_pg_socket_path(Path::new("/run/pg-gate/.s.PGSQL.55432"))
        .expect("missing synthetic PG socket path is allowed at plan time");

    let scratch = r2_scratch("pg-socket");

    // A symlink alias that canonicalizes to a whole runtime root is rejected.
    let run_alias = scratch.join("run-alias");
    std::os::unix::fs::symlink(Path::new("/run"), &run_alias).unwrap();
    assert!(
        validate_pg_socket_path(&run_alias).is_err(),
        "alias resolving to /run must be rejected"
    );

    // Regular file, directory, and symlink-to-file are not sockets.
    let regular = scratch.join("pg-regular");
    std::fs::write(&regular, b"not a socket").unwrap();
    assert!(validate_pg_socket_path(&regular).is_err());

    let dir = scratch.join("pg-dir");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(validate_pg_socket_path(&dir).is_err());

    let link = scratch.join("pg-link");
    std::os::unix::fs::symlink(&regular, &link).unwrap();
    assert!(validate_pg_socket_path(&link).is_err());

    // A real Unix domain socket passes the type check.
    let socket_path = scratch.join("real.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind real Unix socket");
    let normalized =
        validate_pg_socket_path(&socket_path).expect("real Unix socket must be accepted");
    assert_eq!(normalized, socket_path);
    drop(listener);

    // A missing leaf under the scratch root is accepted (plan-time path).
    validate_pg_socket_path(&scratch.join("not-yet.sock"))
        .expect("nonexistent socket leaf is allowed");

    let _ = std::fs::remove_dir_all(&scratch);
}

// ---------------------------------------------------------------------------
// R2 P1-3: stricter MaskFile mode/parent checks and non-UTF-8 argv preservation.
// ---------------------------------------------------------------------------

#[test]
fn r2_p1_3_mask_file_requires_exact_0444_and_sound_parent() {
    let scratch = r2_scratch("mask-strict");

    // Exact permission bits 0o444 are required: 0o400 (owner-only read),
    // 0o555 (read+execute), and writable modes are all rejected.
    for mode in [0o400u32, 0o555, 0o644, 0o666, 0o444 | 0o200] {
        let file = scratch.join(format!("mask-mode-{mode:o}"));
        std::fs::File::create(&file).unwrap();
        std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
        assert!(
            matches!(
                spawn_sandbox::bwrap::validate_empty_mask_file(&file),
                Err(SandboxError::InvalidPath { .. })
            ),
            "mask file mode {mode:o} must be rejected"
        );
    }

    // The canonical 0444 fixture in a 0755 scratch parent passes.
    let sound = scratch.join("sound-0444");
    std::fs::File::create(&sound).unwrap();
    std::fs::set_permissions(&sound, PermissionsExt::from_mode(0o444)).unwrap();
    spawn_sandbox::bwrap::validate_empty_mask_file(&sound)
        .expect("exact 0444 file in a sound parent passes");

    // A world-writable immediate parent is rejected even for a perfect 0444 file.
    let ww_parent = scratch.join("ww-parent");
    std::fs::create_dir_all(&ww_parent).unwrap();
    std::fs::set_permissions(&ww_parent, PermissionsExt::from_mode(0o777)).unwrap();
    let ww_file = ww_parent.join("empty-0444");
    std::fs::File::create(&ww_file).unwrap();
    std::fs::set_permissions(&ww_file, PermissionsExt::from_mode(0o444)).unwrap();
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&ww_file),
        Err(SandboxError::InvalidPath { .. })
    ));
    let _ = std::fs::set_permissions(&ww_parent, PermissionsExt::from_mode(0o755));

    // A symlinked parent directory is rejected (canonical mismatch / parent type).
    let real_parent = scratch.join("real-parent");
    std::fs::create_dir_all(&real_parent).unwrap();
    let real_file = real_parent.join("empty-0444");
    std::fs::File::create(&real_file).unwrap();
    std::fs::set_permissions(&real_file, PermissionsExt::from_mode(0o444)).unwrap();
    let link_parent = scratch.join("link-parent");
    std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
    let aliased = link_parent.join("empty-0444");
    assert!(matches!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&aliased),
        Err(SandboxError::InvalidPath { .. })
    ));

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn r2_p1_3_non_utf8_mask_path_is_preserved_as_osstring_in_argv() {
    let scratch = r2_scratch("nonutf8-mask");

    // File name containing a raw non-UTF-8 byte (0xFF).
    let mut raw = scratch.as_os_str().as_encoded_bytes().to_vec();
    raw.push(b'/');
    raw.extend_from_slice(b"mask-\xff-empty");
    let mask_path = PathBuf::from(OsString::from_vec(raw));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&mask_path)
        .expect("create non-UTF8 mask file");
    drop(file);
    std::fs::set_permissions(&mask_path, PermissionsExt::from_mode(0o444))
        .expect("chmod non-UTF8 mask file to 0444");

    let profile = SandboxProfile::engine_view(
        "codex",
        Path::new("/tmp/ws/worker"),
        &[],
        &[(mask_path.clone(), PathBuf::from("/home/owner/.secret"))],
        vec!["codex".into()],
    );
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("plan with a non-UTF8 mask path");

    let mask_bytes = mask_path.as_os_str().as_encoded_bytes();
    let preserved = plan.argv.windows(3).any(|w| {
        w[0] == OsStr::new("--ro-bind")
            && w[1].as_encoded_bytes() == mask_bytes
            && w[2] == OsStr::new("/home/owner/.secret")
    });
    assert!(
        preserved,
        "non-UTF-8 mask path must survive losslessly in argv: {:?}",
        plan.argv
    );

    // The native OsString argv is directly consumable by std::process::Command.
    let mut command = std::process::Command::new(&plan.program);
    command.args(&plan.argv);
    let command_args: Vec<&OsStr> = command.get_args().collect();
    assert!(
        command_args
            .iter()
            .any(|arg| arg.as_encoded_bytes() == mask_bytes),
        "Command must receive the raw non-UTF-8 argument bytes"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

// ---------------------------------------------------------------------------
// R2 P2-3: MicroVmBackend::plan fails UnsupportedOnHost first; the Firecracker
// bundle helper rejects non-UTF-8 Path inputs with a clean InvalidPath.
// ---------------------------------------------------------------------------

fn r2_firecracker_config() -> MicroVmConfig {
    MicroVmConfig {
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
    }
}

#[test]
fn r2_p2_3_microvm_plan_returns_unsupported_before_any_validation() {
    // Empty command would be a BackendValidation error under the old ordering.
    let profile = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        None,
        None,
        vec![],
    )
    .expect("scenario profile with empty command");

    // Invalid config (vcpus == 0) + empty command: plan must still report the
    // backend-contract UnsupportedOnHost error first.
    let invalid_fc = MicroVmBackend {
        config: MicroVmConfig {
            vcpus: 0,
            ..r2_firecracker_config()
        },
    };
    let err = invalid_fc
        .plan(&profile)
        .expect_err("Firecracker plan must fail closed");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");

    let invalid_vz = MicroVmBackend {
        config: MicroVmConfig {
            hypervisor: VmHypervisor::AppleVirtualization,
            ..invalid_fc.config.clone()
        },
    };
    let err = invalid_vz
        .plan(&profile)
        .expect_err("Apple VZ plan must fail closed first");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
}

#[test]
fn r2_p2_3_firecracker_bundle_rejects_non_utf8_paths_with_clean_error() {
    let profile = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        None,
        None,
        vec!["/bin/true".into()],
    )
    .expect("profile");

    let non_utf8_kernel = PathBuf::from(OsString::from_vec(b"/tmp/n252-r2-kernel-\xFF".to_vec()));
    let vm = MicroVmBackend {
        config: MicroVmConfig {
            kernel_image: non_utf8_kernel,
            ..r2_firecracker_config()
        },
    };
    assert!(
        matches!(
            vm.build_firecracker_config(&profile),
            Err(SandboxError::InvalidPath { .. })
        ),
        "non-UTF-8 kernel_image must be a clean InvalidPath"
    );

    let non_utf8_rootfs = PathBuf::from(OsString::from_vec(
        b"/tmp/n252-r2-rootfs-\xFE.ext4".to_vec(),
    ));
    let vm = MicroVmBackend {
        config: MicroVmConfig {
            rootfs_image: non_utf8_rootfs,
            ..r2_firecracker_config()
        },
    };
    assert!(
        matches!(
            vm.build_firecracker_config(&profile),
            Err(SandboxError::InvalidPath { .. })
        ),
        "non-UTF-8 rootfs_image must be a clean InvalidPath"
    );

    let non_utf8_uds = PathBuf::from(OsString::from_vec(b"/tmp/n252-r2-vsock-\xFD.sock".to_vec()));
    let vm = MicroVmBackend {
        config: MicroVmConfig {
            vsock_uds_path: non_utf8_uds,
            ..r2_firecracker_config()
        },
    };
    assert!(
        matches!(
            vm.build_firecracker_config(&profile),
            Err(SandboxError::InvalidPath { .. })
        ),
        "non-UTF-8 vsock_uds_path must be a clean InvalidPath"
    );

    // A fully valid bundle still builds and embeds the UTF-8 path strings.
    let vm = MicroVmBackend {
        config: r2_firecracker_config(),
    };
    let bundle = vm
        .build_firecracker_config(&profile)
        .expect("valid Firecracker bundle builds");
    assert_eq!(
        bundle.config["vsock"]["uds_path"],
        "/tmp/n252-p2-fc/vsock.sock"
    );
}
