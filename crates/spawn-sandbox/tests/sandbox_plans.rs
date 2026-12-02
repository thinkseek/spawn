#![allow(missing_docs)]

use std::collections::BTreeMap;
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
    BwrapBackend, EnvPolicy, IsolationPolicy, LandlockPolicy, MicroVmBackend, MicroVmConfig,
    MountSpec, NetworkPolicy, PinnedMountKind, ResourceLimits, RootfsMode, SandboxBackend,
    SandboxError, SandboxKind, SandboxProfile, SeccompProfile, SocketMaskPolicy,
    UserNamespacePolicy, VmHypervisor, is_generic_token_env, is_mandatory_secret_env,
    normalize_abs_path, validate_approved_toolchain_path, validate_host_home,
    validate_pg_socket_path, validate_workspace_path,
};

/// Monotonic counter for unique R2 regression scratch directories.
static R2_SCRATCH_NEXT: AtomicU64 = AtomicU64::new(0);

/// Create and return a unique short-lived scratch directory under `/tmp` for
/// R2/R3 filesystem regression fixtures.
///
/// The temp root is canonicalized first (so a `TMPDIR` spelling with a symlink
/// cannot make the returned path differ from the path the planner
/// canonicalizes) and the fixture directory is created with mode `0o700` so
/// pinned-mount trusted-chain checks see a sound immediate parent.
fn r2_scratch(label: &str) -> PathBuf {
    let ordinal = R2_SCRATCH_NEXT.fetch_add(1, Ordering::Relaxed);
    let temp_root =
        std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    let dir = temp_root.join(format!(
        "n252-p2-r2-{label}-{}-{ordinal}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create R2 scratch dir");
    #[cfg(unix)]
    std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700))
        .expect("chmod 0700 R2 scratch dir");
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
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let dir = temp_root.join(format!("n252-p2-mask-{}-{ordinal}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create mask scratch dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 mask scratch dir");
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
    // P1-7 (Codex R3): gate presets request `--new-session` (TIOCSTI hardening).
    assert!(
        argv_has(&plan.argv, "--new-session"),
        "gate build argv must carry --new-session: {:?}",
        plan.argv
    );
    // P1-2 (Codex R3): the wholesale `RoBind { /, / }` is replaced by the
    // eight immutable FHS roots as `--ro-bind-try` mounts.
    for root in [
        "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/libx32", "/etc",
    ] {
        assert!(
            triple_index(&plan.argv, "--ro-bind-try", root, root).is_some(),
            "FHS root {root} must be emitted as --ro-bind-try {root} {root}"
        );
    }
    assert!(
        !plan
            .argv
            .windows(3)
            .any(|w| window_eq(w, &["--ro-bind", "/", "/"])),
        "gate build must not carry a wholesale `--ro-bind / /`: {:?}",
        plan.argv
    );
    // The synthetic fixture carries no MaskFile/UnixSocket pins.
    assert!(plan.pinned_mounts.is_empty());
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
fn gate_scenario_stacks_runtime_shields_before_limited_systemd_scope() {
    let backend = BwrapBackend::default();
    // P2-2 (Codex R3): the named cgroup-delegation path is rejected
    // everywhere; the scenario happy path carries mutated memory/CPU/PID
    // limits instead and the planner renders exact systemd properties with
    // no `Delegate=yes`.
    let mut scenario = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        None,
        None,
        vec!["sh".into(), "rsi/scenarios/029.sh".into()],
    )
    .expect("gate scenario profile");
    scenario.limits = ResourceLimits {
        memory_max_bytes: Some(512 * 1024 * 1024),
        cpu_quota_us: Some((12_340, 100_000)),
        pids_max: Some(256),
        ..ResourceLimits::default()
    };
    let s_plan = backend.plan(&scenario).expect("scenario plan");
    assert_eq!(s_plan.program, Path::new("systemd-run"));
    // P1-6: the long `--property=K=V` form is always used (never `-p=K=V`),
    // with the exact basis-point CPU rendering and byte-exact memory.
    for expected in [
        "--property=MemoryMax=536870912",
        "--property=CPUQuota=12.34%",
        "--property=CPUQuotaPeriodSec=100000us",
        "--property=TasksMax=256",
    ] {
        assert!(
            argv_has(&s_plan.argv, expected),
            "missing {expected} in {:?}",
            s_plan.argv
        );
    }
    assert!(
        !s_plan
            .argv
            .iter()
            .any(|a| a.as_encoded_bytes().starts_with(b"-p=")),
        "short -p= properties must not be emitted: {:?}",
        s_plan.argv
    );
    assert!(
        !s_plan
            .argv
            .iter()
            .any(|a| a.to_string_lossy().contains("Delegate")),
        "named cgroup delegation must not emit any Delegate property: {:?}",
        s_plan.argv
    );
    // P1-7: gate scenarios run detached with TIOCSTI-hardening session flags.
    assert!(argv_has(&s_plan.argv, "--new-session"));
    // Shield order: /tmp, /var/tmp, /run, /var/run, then the host home
    // shield; the workspace bind stacks after the /tmp shield.
    let s_tmp_shield = pair_index(&s_plan.argv, "--tmpfs", "/tmp").expect("/tmp shield");
    let s_var_tmp_shield =
        pair_index(&s_plan.argv, "--tmpfs", "/var/tmp").expect("/var/tmp shield");
    let s_run_shield = pair_index(&s_plan.argv, "--tmpfs", "/run").expect("/run shield");
    let s_var_run_shield =
        pair_index(&s_plan.argv, "--tmpfs", "/var/run").expect("/var/run shield");
    let s_shield = pair_index(&s_plan.argv, "--tmpfs", "/home/owner").expect("home shield");
    assert!(s_tmp_shield < s_var_tmp_shield);
    assert!(s_var_tmp_shield < s_run_shield);
    assert!(s_run_shield < s_var_run_shield);
    assert!(s_var_run_shield < s_shield);
    let ws_bind = triple_index(
        &s_plan.argv,
        "--bind",
        "/tmp/gate/candidate",
        "/tmp/gate/candidate",
    )
    .expect("workspace rw bind emitted");
    assert!(
        s_tmp_shield < ws_bind,
        "workspace bind stacks after /tmp shield"
    );
    // No notes-only enforcement claims survive the fail-closed contract.
    assert!(s_plan.notes.is_empty());
    assert!(s_plan.pinned_mounts.is_empty());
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
            target: PathBuf::from("usr/bin"),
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
        // R3 P1-6: the six named CI/registry provider tokens and the
        // `*_SESSION_TOKEN` family representative.
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITLAB_TOKEN",
        "NPM_TOKEN",
        "CARGO_REGISTRY_TOKEN",
        "AWS_SESSION_TOKEN",
        "MY_APP_ACCESS_TOKEN",
        "MY_APP_REFRESH_TOKEN",
        "MY_APP_BEARER_TOKEN",
        "MY_APP_API_TOKEN",
        "MY_APP_PRIVATE_KEY",
        // R4 P1-5: the catch-all `*TOKEN*` tier pins these named provider
        // tokens as mandatory and un-bypassable even without a dedicated arm.
        "HF_TOKEN",
        "SLACK_BOT_TOKEN",
        "SLACK_APP_TOKEN",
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
    // R4 P1-5: exactly the three neutral trace-label keys are allowlistable
    // through the generic tier; every other `*TOKEN*` name (including the
    // R4-pinned HF/Slack provider tokens) is mandatory-denied.
    assert_eq!(
        spawn_sandbox::ALLOWLISTABLE_NEUTRAL_TOKEN_KEYS,
        ["BUILD_TRACE_TOKEN", "CI_TRACE_TOKEN", "SPAN_TRACE_TOKEN"]
    );
    for neutral in spawn_sandbox::ALLOWLISTABLE_NEUTRAL_TOKEN_KEYS {
        assert!(
            is_generic_token_env(neutral),
            "{neutral} is a generic token key"
        );
        assert!(
            !is_mandatory_secret_env(neutral),
            "{neutral} is neutral, not mandatory"
        );
    }
    for pinned in ["HF_TOKEN", "SLACK_BOT_TOKEN", "SLACK_APP_TOKEN", "hf_token"] {
        assert!(
            is_mandatory_secret_env(pinned),
            "{pinned} must be mandatory"
        );
    }
    // R3 P1-6: the six named provider/registry tokens and the session-token
    // family are mandatory classifiers (case-insensitive).
    for key in [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITLAB_TOKEN",
        "NPM_TOKEN",
        "CARGO_REGISTRY_TOKEN",
        "AWS_SESSION_TOKEN",
        "github_token",
        "HF_TOKEN",
        "SLACK_BOT_TOKEN",
    ] {
        assert!(is_mandatory_secret_env(key), "{key} must be mandatory");
    }
}

#[test]
fn p1_4_generic_token_is_denied_by_default_but_allowlistable() {
    // R3 P1-6: every real provider/CI/registry credential name is now in the
    // mandatory tier and therefore NOT a generic-allowlist candidate.
    assert!(is_generic_token_env("GITHUB_TOKEN"));
    assert!(is_mandatory_secret_env("GITHUB_TOKEN"));
    assert!(is_mandatory_secret_env("SPAWN_SERVE_TOKEN"));

    // The named credential keys are blocked even when inserted into BOTH
    // `vars` and `explicit_safe_keys` (the mandatory tier runs first and is
    // un-bypassable at plan level).
    for key in [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITLAB_TOKEN",
        "NPM_TOKEN",
        "CARGO_REGISTRY_TOKEN",
        "AWS_SESSION_TOKEN",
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
        let err = BwrapBackend::default().plan(&smuggled).expect_err(&format!(
            "mandatory key {key} must be blocked even with an explicit safe key"
        ));
        match err {
            SandboxError::SecretEnvLeak { key: leaked } => assert_eq!(leaked, key),
            other => panic!("{key} must be SecretEnvLeak, got {other:?}"),
        }
    }

    // A neutral build-label token (`BUILD_TRACE_TOKEN`) is generic
    // (`*TOKEN*`) but NOT mandatory: default-deny, then an explicit safe-key
    // entry permits it and the value reaches the argv `--setenv` stream. It
    // is the ONLY allowlistable token fixture in the contract.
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
        systemd_user_env: BTreeMap::default(),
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
        systemd_user_env: BTreeMap::default(),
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

    // R3 P1-3: a synthetic not-yet-created socket path now fails closed (the
    // gate provisions PostgreSQL before planning the scenario; a missing
    // source must not become a deferred bwrap launch failure).
    let missing_root_socket = Path::new("/run/pg-gate/.s.PGSQL.55432");
    assert!(matches!(
        validate_pg_socket_path(missing_root_socket),
        Err(SandboxError::InvalidPath { .. })
    ));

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

    // R3 P1-3: a missing leaf under the scratch root is rejected too.
    assert!(matches!(
        validate_pg_socket_path(&scratch.join("not-yet.sock")),
        Err(SandboxError::InvalidPath { .. })
    ));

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

// ---------------------------------------------------------------------------
// R3 Codex High findings: recursive secret scan + `.cargo` state machine,
// shield-covering validators, socket-in-tree audit/coverage, identity pins,
// trusted ancestor chains, delegate fail-closed, and `--new-session` gating.
// ---------------------------------------------------------------------------

/// A real bound Unix domain socket living in a canonical `0o700` scratch
/// directory. The listener stays alive until [`TempUnixSocket::close`] or
/// drop; drop removes the socket path and the directory.
struct TempUnixSocket {
    path: PathBuf,
    dir: PathBuf,
    listener: Option<UnixListener>,
}

impl TempUnixSocket {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let ordinal = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let dir = temp_root.join(format!(
            "n252-pr410-r3-{label}-{}-{ordinal}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create socket scratch dir");
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700))
            .expect("chmod 0700 socket scratch dir");
        let path = dir.join("pg.sock");
        let listener = UnixListener::bind(&path).expect("bind temp Unix socket");
        Self {
            path,
            dir,
            listener: Some(listener),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Close the listening socket while leaving the pathname in place so a
    /// test can replace it with another inode.
    fn close(&mut self) {
        self.listener = None;
    }
}

impl Drop for TempUnixSocket {
    fn drop(&mut self) {
        self.listener = None;
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

#[test]
fn r3_p1_1_recursive_secret_scan_catches_nested_entries_and_cargo_state() {
    let root = r2_scratch("r3-recursive-secrets");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    // A credential store nested two levels below the mapped root is caught by
    // the explicit-stack recursive walk.
    let tree_ssh = root.join("tree-ssh");
    std::fs::create_dir_all(tree_ssh.join("toolchain/.ssh")).unwrap();
    std::fs::write(tree_ssh.join("toolchain/.ssh/id_rsa"), b"fake-key").unwrap();
    assert!(matches!(
        validate_workspace_path(&tree_ssh, &home),
        Err(SandboxError::InvalidPath { .. })
    ));

    // A credential file nested under a generic directory is caught too.
    let tree_pgpass = root.join("tree-pgpass");
    std::fs::create_dir_all(tree_pgpass.join("nested/deep")).unwrap();
    std::fs::write(tree_pgpass.join("nested/deep/.pgpass"), b"localhost:5432:x").unwrap();
    assert!(validate_workspace_path(&tree_pgpass, &home).is_err());

    // `.cargo/credentials.toml` and `.cargo/bin` are denied by the explicit
    // `.cargo` state machine (the `.cargo` entry itself is already denied).
    let cargo_creds = root.join("cargo-creds");
    std::fs::create_dir_all(cargo_creds.join(".cargo")).unwrap();
    std::fs::write(cargo_creds.join(".cargo/credentials.toml"), b"token").unwrap();
    assert!(validate_workspace_path(&cargo_creds, &home).is_err());

    let cargo_bin = root.join("cargo-bin");
    std::fs::create_dir_all(cargo_bin.join(".cargo/bin")).unwrap();
    assert!(validate_workspace_path(&cargo_bin, &home).is_err());

    let cargo_root = root.join("cargo-root");
    std::fs::create_dir_all(cargo_root.join(".cargo")).unwrap();
    assert!(validate_workspace_path(&cargo_root.join(".cargo"), &home).is_err());

    // The `.cargo/registry` cache root is the explicit exception: validating
    // the registry root itself (as gate_build does for cargo_registry_ro)
    // walks the registry tree and accepts the index layout.
    let cargo_registry = root.join("cargo-home/.cargo/registry");
    std::fs::create_dir_all(cargo_registry.join("index/crates.io")).unwrap();
    std::fs::write(cargo_registry.join("index/crates.io/idx"), b"{}").unwrap();
    validate_approved_toolchain_path(&cargo_registry, &home)
        .expect(".cargo/registry tree is the allowed cargo exception");
    validate_workspace_path(&cargo_registry, &home)
        .expect("registry root also validates as a workspace path");

    // A clean nested source tree is accepted.
    let clean = root.join("clean");
    std::fs::create_dir_all(clean.join("src/bin")).unwrap();
    std::fs::write(clean.join("Cargo.toml"), b"[package]\nname='x'\n").unwrap();
    std::fs::write(clean.join("src/bin/main.rs"), b"fn main() {}").unwrap();
    validate_workspace_path(&clean, &home).expect("clean nested tree accepted");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_p1_1_rejects_unsafe_symlink_inside_mounted_tree() {
    let root = r2_scratch("r3-symlink-escape");
    let home = root.join("home");
    let ssh_store = home.join(".ssh");
    std::fs::create_dir_all(&ssh_store).unwrap();
    std::fs::write(ssh_store.join("id_rsa"), b"fake-key").unwrap();

    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    // A symlink inside the mounted tree points at the protected home root.
    std::os::unix::fs::symlink(&home, tree.join("home-link")).unwrap();

    let err = validate_workspace_path(&tree, &home)
        .expect_err("symlink escaping into the protected home must fail closed");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_p1_2_shield_covering_validators_reject_var_and_root() {
    let home = Path::new("/home/owner");
    for forbidden in ["/", "/var", "/var/run", "/run", "/tmp", "/var/tmp"] {
        let path = Path::new(forbidden);
        assert!(
            validate_workspace_path(path, home).is_err(),
            "workspace {forbidden} covers a runtime shield and must be rejected"
        );
        assert!(
            validate_approved_toolchain_path(path, home).is_err(),
            "approved path {forbidden} covers a runtime shield and must be rejected"
        );
    }
    // Descendants of a shield are the legitimate stacked sub-path shape.
    validate_workspace_path(Path::new("/tmp/gate/candidate"), home)
        .expect("descendant /tmp/gate/candidate is an allowed stacked workspace");
    validate_approved_toolchain_path(Path::new("/run/pg-gate"), home)
        .expect("descendant /run/pg-gate is an allowed approved sub-path");
}

#[test]
fn r3_p1_2_socket_in_mounted_tree_rejected_but_later_tmpfs_covers() {
    let root = r2_scratch("r3-socket-audit");
    let sock_dir = root.join("sockets");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let socket_path = sock_dir.join("pg.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind socket inside audited tree");

    let isolation = IsolationPolicy {
        unshare_pid: true,
        die_with_parent: true,
        userns: UserNamespacePolicy::Disabled,
        // R4 P1-3: mask_host_sockets + Inherited networking is now rejected
        // (abstract host sockets stay reachable); this test exercises the
        // pathname socket tree audit, so it uses LoopbackOnly.
        network: NetworkPolicy::LoopbackOnly,
        landlock: LandlockPolicy::default(),
        seccomp: SeccompProfile::Disabled,
        socket_mask: SocketMaskPolicy {
            mask_host_sockets: true,
            allow_sockets: vec![],
        },
        undumpable: false,
        new_session: false,
    };
    let base_profile = || SandboxProfile {
        kind: SandboxKind::GateScenario,
        name: "r3-socket-audit".to_string(),
        workdir: Some(root.clone()),
        mounts: vec![MountSpec::RwBind {
            src: root.clone(),
            dst: root.clone(),
        }],
        env: EnvPolicy::default(),
        isolation: isolation.clone(),
        limits: ResourceLimits::default(),
        command: vec!["/bin/true".to_string()],
    };

    let err = BwrapBackend::default()
        .plan(&base_profile())
        .expect_err("unallowlisted socket in a mounted tree must fail the plan");
    assert!(matches!(err, SandboxError::BackendValidation(_)), "{err:?}");
    assert!(
        err.to_string().contains("pg.sock"),
        "error must name the offending socket: {err}"
    );

    // A later Tmpfs over the socket's parent directory hides the socket node.
    let mut covered = base_profile();
    covered.mounts.push(MountSpec::Tmpfs {
        dst: sock_dir.clone(),
        size_bytes: None,
    });
    let plan = BwrapBackend::default()
        .plan(&covered)
        .expect("a later Tmpfs over the socket parent covers the socket");
    assert!(plan.pinned_mounts.is_empty());

    // A later MaskFile at the exact socket destination shadows the socket.
    let mask_file = TempMaskFile::new();
    let mut masked = base_profile();
    masked.mounts.push(MountSpec::MaskFile {
        empty_file: mask_file.path().to_path_buf(),
        dst: socket_path.clone(),
    });
    let plan = BwrapBackend::default()
        .plan(&masked)
        .expect("a later MaskFile at the socket path covers the socket");
    assert_eq!(plan.pinned_mounts.len(), 1);
    assert_eq!(plan.pinned_mounts[0].kind, PinnedMountKind::MaskFile);

    drop(listener);
    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_p1_3_real_pg_socket_pin_verifies_and_build_command() {
    let sock = TempUnixSocket::new("r3-pg-pin");
    let scenario = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        Some(sock.path()),
        None,
        vec!["sh".into(), "-c".into(), "true".into()],
    )
    .expect("gate scenario with a real PostgreSQL-style socket");
    let plan = BwrapBackend::default()
        .plan(&scenario)
        .expect("scenario plan with identity-pinned socket");
    assert_eq!(plan.program, Path::new("bwrap"));

    let socket_bytes = sock.path().as_os_str().as_encoded_bytes();
    assert!(
        plan.argv.windows(3).any(|w| {
            w[0] == OsStr::new("--ro-bind")
                && w[1].as_encoded_bytes() == socket_bytes
                && w[2].as_encoded_bytes() == socket_bytes
        }),
        "socket must be emitted as a strict --ro-bind src dst: {:?}",
        plan.argv
    );
    assert_eq!(plan.pinned_mounts.len(), 1);
    let pin = &plan.pinned_mounts[0];
    assert_eq!(pin.kind, PinnedMountKind::UnixSocket);
    assert_eq!(pin.src, sock.path());
    assert_eq!(pin.dst, sock.path());

    plan.verify_pinned_mounts()
        .expect("the live socket pin must verify against the current inode");
    let command = plan
        .build_command()
        .expect("build_command runs verification and constructs the Command");
    let command_args: Vec<&OsStr> = command.get_args().collect();
    assert!(
        command_args
            .iter()
            .any(|arg| arg.as_encoded_bytes() == socket_bytes),
        "Command argv must carry the socket path"
    );
}

#[test]
fn r3_p1_4_untrusted_grandparent_chain_rejected() {
    let root = r2_scratch("r3-chain-grand");

    // A world-writable grandparent without the root-owned sticky bit fails the
    // higher-ancestor rule even though the immediate parent is sound.
    let evil_grand = root.join("evil-grand");
    std::fs::create_dir_all(evil_grand.join("parent")).unwrap();
    std::fs::set_permissions(&evil_grand, PermissionsExt::from_mode(0o777)).unwrap();
    let bad_mask = evil_grand.join("parent/empty-0444");
    let file = std::fs::File::create(&bad_mask).unwrap();
    drop(file);
    std::fs::set_permissions(&bad_mask, PermissionsExt::from_mode(0o444)).unwrap();
    let err = spawn_sandbox::bwrap::validate_empty_mask_file(&bad_mask)
        .expect_err("world-writable non-sticky grandparent must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
    assert!(
        err.to_string().contains("sticky"),
        "error should cite the sticky rule: {err}"
    );

    // A symlinked grandparent component fails the canonical-equality rule.
    let real_grand = root.join("real-grand");
    std::fs::create_dir_all(real_grand.join("parent")).unwrap();
    let good_mask = real_grand.join("parent/empty-0444");
    std::fs::File::create(&good_mask).unwrap();
    std::fs::set_permissions(&good_mask, PermissionsExt::from_mode(0o444)).unwrap();
    let link_grand = root.join("link-grand");
    std::os::unix::fs::symlink(&real_grand, &link_grand).unwrap();
    let aliased_mask = link_grand.join("parent/empty-0444");
    assert!(
        spawn_sandbox::bwrap::validate_empty_mask_file(&aliased_mask).is_err(),
        "symlinked grandparent must be rejected"
    );

    // The same perfect mask under a sound 0700 grandparent passes.
    let sound_grand = root.join("sound-grand");
    std::fs::create_dir_all(sound_grand.join("parent")).unwrap();
    let sound_mask = sound_grand.join("parent/empty-0444");
    std::fs::File::create(&sound_mask).unwrap();
    std::fs::set_permissions(&sound_mask, PermissionsExt::from_mode(0o444)).unwrap();
    spawn_sandbox::bwrap::validate_empty_mask_file(&sound_mask)
        .expect("mask under a fully sound chain passes");

    let _ = std::fs::set_permissions(&evil_grand, PermissionsExt::from_mode(0o755));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_p1_4_mask_inode_swap_fails_verify_and_build_command() {
    let mask = TempMaskFile::new();
    let profile = SandboxProfile::engine_view(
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
        .plan(&profile)
        .expect("engine plan with a MaskFile identity pin");
    assert_eq!(plan.pinned_mounts.len(), 1);
    assert_eq!(plan.pinned_mounts[0].kind, PinnedMountKind::MaskFile);
    plan.verify_pinned_mounts()
        .expect("mask pin verifies before the swap");

    // Swap the pinned inode: a fresh empty 0444 file renamed over the path.
    let replacement = mask.path().parent().unwrap().join("empty-0444-replacement");
    let replacement_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&replacement)
        .unwrap();
    drop(replacement_file);
    std::fs::set_permissions(&replacement, PermissionsExt::from_mode(0o444)).unwrap();
    std::fs::rename(&replacement, mask.path()).expect("rename replacement over pinned mask");

    let verify_err = plan
        .verify_pinned_mounts()
        .expect_err("inode swap must fail pinned-mount verification");
    assert!(
        matches!(verify_err, SandboxError::BackendValidation(_)),
        "{verify_err:?}"
    );
    let build_err = plan
        .build_command()
        .expect_err("build_command must re-verify and refuse the swapped pin");
    assert!(
        matches!(build_err, SandboxError::BackendValidation(_)),
        "{build_err:?}"
    );
}

#[test]
fn r3_p1_4_socket_inode_swap_fails_verify() {
    let mut sock = TempUnixSocket::new("r3-sock-swap");
    let scenario = SandboxProfile::gate_scenario(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        Some(sock.path()),
        None,
        vec!["sh".into()],
    )
    .expect("scenario with a pinned socket");
    let plan = BwrapBackend::default()
        .plan(&scenario)
        .expect("socket plan with pin");
    assert_eq!(plan.pinned_mounts.len(), 1);
    plan.verify_pinned_mounts()
        .expect("socket pin verifies before the swap");

    // Replace the listening socket inode with a regular file at the same path.
    let path = sock.path().to_path_buf();
    sock.close();
    std::fs::remove_file(&path).expect("remove the socket path");
    std::fs::write(&path, b"not a socket").expect("place a regular file at the socket path");

    assert!(
        plan.verify_pinned_mounts().is_err(),
        "socket inode/type swap must fail verification"
    );
    assert!(
        plan.build_command().is_err(),
        "build_command must refuse the swapped socket"
    );
}

#[test]
fn r3_p2_2_explicit_delegate_subtree_fails_plan() {
    let mut profile = gate_build_fixture();
    profile.limits.delegate_cgroup_subtree = Some("spawn-r3-delegate".to_string());
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("named cgroup delegation must fail closed at plan time");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");

    // The cgroup compiler enforces the same contract independently.
    let limits = ResourceLimits {
        delegate_cgroup_subtree: Some("spawn-r3-delegate".to_string()),
        ..ResourceLimits::default()
    };
    assert!(matches!(
        limits.compile_cgroup_plan("spawn-gate-build"),
        Err(SandboxError::UnsupportedOnHost(_))
    ));
}

#[test]
fn r3_p1_7_gate_argv_carries_new_session_but_engine_and_probe_do_not() {
    let gate_plan = BwrapBackend::default()
        .plan(&gate_build_fixture())
        .expect("gate build plan");
    assert!(
        argv_has(&gate_plan.argv, "--new-session"),
        "gate presets must emit --new-session"
    );

    let probe = SandboxProfile::probe_profile(Path::new("/tmp/n252-r3-probe"));
    let probe_plan = BwrapBackend::default().plan(&probe).expect("probe plan");
    assert!(
        !argv_has(&probe_plan.argv, "--new-session"),
        "the host probe mirrors the interactive engine view and must not set a new session"
    );

    let engine = SandboxProfile::engine_view(
        "codex",
        Path::new("/tmp/ws/worker"),
        &[],
        &[],
        vec!["codex".into()],
    );
    let engine_plan = BwrapBackend::default()
        .plan(&engine)
        .expect("engine view plan");
    assert!(
        !argv_has(&engine_plan.argv, "--new-session"),
        "the interactive engine view must keep the pane foreground process group"
    );
}

// ===========================================================================
// Codex High R4 (PR #410): sequential mount-layout state machine, kernel-order
// symlink resolution, final gate-bind re-audit, and post-plan mutation checks.
// ===========================================================================

/// R4-compatible isolation literal: only flags the bwrap planner actually
/// compiles (PID + parent-death, no userns map, explicit network mode), with
/// Landlock/seccomp/undumpable disabled so `ensure_isolation_supported` accepts
/// the profile. `mask_host_sockets` selects the recursive socket audit pass.
fn r4_isolation(mask_host_sockets: bool, network: NetworkPolicy) -> IsolationPolicy {
    IsolationPolicy {
        unshare_pid: true,
        die_with_parent: true,
        userns: UserNamespacePolicy::Disabled,
        network,
        landlock: LandlockPolicy::default(),
        seccomp: SeccompProfile::Disabled,
        socket_mask: SocketMaskPolicy {
            mask_host_sockets,
            allow_sockets: Vec::new(),
        },
        undumpable: false,
        new_session: false,
    }
}

/// A minimal Engine-kind profile with the given ordered mounts. The caller
/// must include a writable mount (RwBind/Tmpfs) when planning through
/// [`BwrapBackend`], which requires at least one writable root.
fn r4_engine_profile(
    name: &str,
    mounts: Vec<MountSpec>,
    isolation: IsolationPolicy,
) -> SandboxProfile {
    SandboxProfile {
        kind: SandboxKind::Engine {
            engine_id: "codex".to_string(),
        },
        name: name.to_string(),
        workdir: None,
        mounts,
        env: EnvPolicy::default(),
        isolation,
        limits: ResourceLimits::default(),
        command: vec!["/bin/true".to_string()],
    }
}

#[test]
fn r4_p1_1_symlink_alias_anchor_over_parent_bind_rejected() {
    // Mandated R4 P1-1 case 1: a Symlink alias `/mnt/r -> /run` emitted
    // first, then a generic bind onto the alias's PARENT anchor `/mnt`, must
    // fail the sequential layout state machine: the later bind stacks over
    // the earlier alias whose target reaches the protected `/run` root.
    let profile = r4_engine_profile(
        "r4-p1-1-alias-anchor",
        vec![
            MountSpec::Symlink {
                target: PathBuf::from("/run"),
                link: PathBuf::from("/mnt/r"),
            },
            MountSpec::RoBind {
                src: PathBuf::from("/opt/ok"),
                dst: PathBuf::from("/mnt"),
            },
            // Writable-root requirement only; emitted after the two mounts
            // under test so it is not part of their preceding state.
            MountSpec::Tmpfs {
                dst: PathBuf::from("/tmp/r4-p1-1-alias-writable"),
                size_bytes: None,
            },
        ],
        r4_isolation(false, NetworkPolicy::LoopbackOnly),
    );
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("bind over a protected Symlink alias anchor must fail");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("Symlink alias"), "{message}");
    assert!(message.contains("stacks over the earlier"), "{message}");
    assert!(
        message.contains("/mnt/r") && message.contains("/run"),
        "{message}"
    );
}

#[test]
fn r4_p1_1_var_source_after_var_run_shield_rejected() {
    // Mandated R4 P1-1 case 2: a `/var/run` Tmpfs shield emitted first, then
    // a bind whose SOURCE is the ancestor `/var` (re-exposing the shielded
    // runtime tree at `/opt/leaked_var`) must fail the source directional
    // check against the earlier shield.
    let profile = r4_engine_profile(
        "r4-p1-1-var-source",
        vec![
            MountSpec::Tmpfs {
                dst: PathBuf::from("/var/run"),
                size_bytes: None,
            },
            MountSpec::RoBind {
                src: PathBuf::from("/var"),
                dst: PathBuf::from("/opt/leaked_var"),
            },
        ],
        r4_isolation(false, NetworkPolicy::LoopbackOnly),
    );
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("binding an ancestor of an earlier Tmpfs shield must fail");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
    let message = err.to_string();
    assert!(
        message.contains("ancestor of the earlier Tmpfs shield"),
        "{message}"
    );
    assert!(
        message.contains("/var/run") && message.contains("/var"),
        "{message}"
    );
}

#[cfg(unix)]
#[test]
fn r4_p1_2_kernel_order_symlink_expands_before_parent_components() {
    use spawn_sandbox::profile::resolve_symlink_target_kernel_order;

    let root = r2_scratch("r4-p1-2-kernel-order");
    // `sublink` is a symlink to the deeper real directory `deep/a/b`.
    std::fs::create_dir_all(root.join("deep/a/b")).expect("deep/a/b fixture");
    std::os::unix::fs::symlink(Path::new("deep/a/b"), root.join("sublink"))
        .expect("sublink -> deep/a/b");

    // Kernel path resolution expands `sublink` to `deep/a/b` AT that step
    // before applying the two trailing `..`, yielding `<root>/deep/etc`.
    // A lexical-only collapse would apply `..` to the unexpanded spelling
    // and land outside the scratch root.
    let resolved =
        resolve_symlink_target_kernel_order(&root.join("alias"), Path::new("sublink/../../etc"))
            .expect("kernel-order symlink resolution");
    assert_eq!(resolved, root.join("deep/etc"));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p1_2_mutated_gate_bind_with_credential_entries_rejected() {
    // A GateBuild-kind literal (or a preset mutated after construction)
    // carrying a caller scratch RwBind that contains a known credential
    // entry must be rejected by the FINAL mount-stream credential re-audit,
    // even with host socket masking disabled.
    for entry in [".pgpass", ".claude.json"] {
        let label = format!("r4-p1-2-mut-{entry}");
        let root = r2_scratch(&label);
        std::fs::write(root.join(entry), b"credential-material").expect("plant credential");
        let profile = SandboxProfile {
            kind: SandboxKind::GateBuild,
            name: label.clone(),
            workdir: None,
            mounts: vec![MountSpec::RwBind {
                src: root.clone(),
                dst: root.clone(),
            }],
            env: EnvPolicy::default(),
            isolation: r4_isolation(false, NetworkPolicy::LoopbackOnly),
            limits: ResourceLimits::default(),
            command: vec!["/bin/true".to_string()],
        };
        let err = BwrapBackend::default()
            .plan(&profile)
            .expect_err(&format!("gate bind containing {entry} must be rejected"));
        assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
        let message = err.to_string();
        assert!(
            message.contains(entry),
            "error must name {entry}: {message}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(unix)]
#[test]
fn r4_p1_2_credential_planted_after_plan_fails_verify_and_prepare() {
    // Plan a clean GateBuild scratch tree with socket masking on: the plan
    // records one `is_gate` AuditedDir. Planting a credential entry AFTER
    // planning must make both `verify_pinned_mounts` and `prepare_launch`
    // fail closed with the post-planning credential diagnostic.
    let root = r2_scratch("r4-p1-2-rescan");
    let profile = SandboxProfile {
        kind: SandboxKind::GateBuild,
        name: "r4-p1-2-rescan".to_string(),
        workdir: None,
        mounts: vec![MountSpec::RwBind {
            src: root.clone(),
            dst: root.clone(),
        }],
        env: EnvPolicy::default(),
        isolation: r4_isolation(true, NetworkPolicy::LoopbackOnly),
        limits: ResourceLimits::default(),
        command: vec!["/bin/true".to_string()],
    };
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("clean gate scratch tree plans with one audited dir");
    assert_eq!(plan.audited_dirs.len(), 1, "{:?}", plan.audited_dirs);
    assert!(plan.audited_dirs[0].is_gate);
    assert!(plan.audited_dirs[0].known_sockets.is_empty());

    let planted = root.join(".git-credentials");
    std::fs::write(&planted, b"https://user:secret@example.com\n")
        .expect("plant post-plan credential");

    let verify_err = plan
        .verify_pinned_mounts()
        .expect_err("post-plan credential must fail verification");
    assert!(
        matches!(verify_err, SandboxError::InvalidPath { .. }),
        "{verify_err:?}"
    );
    let verify_msg = verify_err.to_string();
    assert!(verify_msg.contains(".git-credentials"), "{verify_msg}");
    assert!(verify_msg.contains("after planning"), "{verify_msg}");

    let prepare_err = plan
        .prepare_launch()
        .expect_err("prepare_launch must re-run the credential rescan");
    let prepare_msg = prepare_err.to_string();
    assert!(prepare_msg.contains(".git-credentials"), "{prepare_msg}");
    assert!(prepare_msg.contains("after planning"), "{prepare_msg}");

    let _ = std::fs::remove_file(&planted);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p1_3_regular_file_generic_bind_passes_without_audited_dir() {
    // A generic bind whose source is an ordinary regular file is classified
    // with symlink_metadata before any directory walk and passes; it must not
    // produce an AuditedDir record (only real directories are re-checked).
    let root = r2_scratch("r4-p1-3-regular-file");
    let file = root.join("notes.txt");
    std::fs::write(&file, b"ordinary build notes\n").expect("write regular file");
    std::fs::set_permissions(&file, PermissionsExt::from_mode(0o644)).expect("chmod file");

    let profile = r4_engine_profile(
        "r4-p1-3-regular-file",
        vec![
            MountSpec::Tmpfs {
                dst: PathBuf::from("/tmp/r4-p1-3-file-shield"),
                size_bytes: None,
            },
            MountSpec::RoBind {
                src: file.clone(),
                dst: PathBuf::from("/home/owner/notes.txt"),
            },
        ],
        r4_isolation(true, NetworkPolicy::LoopbackOnly),
    );
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("regular-file generic bind is accepted");
    assert!(plan.audited_dirs.is_empty(), "{:?}", plan.audited_dirs);
    assert!(
        plan.argv.windows(3).any(|w| {
            w[0] == OsStr::new("--ro-bind")
                && w[1] == file.as_os_str()
                && w[2] == OsStr::new("/home/owner/notes.txt")
        }),
        "the regular file bind must be emitted: {:?}",
        plan.argv
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Restore a directory's permissions on drop so a panic in a permission
/// fixture cannot leave an unreadable/locked scratch tree behind.
struct R4RestoreMode {
    path: PathBuf,
    mode: u32,
}

impl Drop for R4RestoreMode {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, PermissionsExt::from_mode(self.mode));
    }
}

#[cfg(unix)]
#[test]
fn r4_p1_3_searchable_unreadable_0111_dir_outside_etc_fails_closed() {
    // Outside an /etc subtree, a directory that is searchable (0111: execute
    // but no read) makes read_dir fail with EACCES while entries could hide
    // sockets; the audit must fail closed with the permission diagnostic.
    let root = r2_scratch("r4-p1-3-0111-outside-etc");
    let locked = root.join("locked");
    std::fs::create_dir_all(&locked).expect("locked dir");
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o111)).expect("chmod 0111");
    let restore = R4RestoreMode {
        path: locked.clone(),
        mode: 0o700,
    };

    let profile = r4_engine_profile(
        "r4-p1-3-0111",
        vec![MountSpec::RwBind {
            src: root.clone(),
            dst: root.clone(),
        }],
        r4_isolation(true, NetworkPolicy::LoopbackOnly),
    );
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("searchable-but-unreadable tree outside /etc must fail closed");
    assert!(matches!(err, SandboxError::BackendValidation(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("permission denied"), "{message}");
    assert!(message.contains("locked"), "{message}");

    // Explicit cleanup after the guard restores the mode.
    drop(restore);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p1_3_inherited_network_with_socket_mask_rejected() {
    // mask_host_sockets cannot combine with NetworkPolicy::Inherited: host
    // ABSTRACT Unix sockets stay reachable through the shared netns and no
    // mount audit can cover them.
    let root = r2_scratch("r4-p1-3-inherited");
    let profile = r4_engine_profile(
        "r4-p1-3-inherited",
        vec![MountSpec::RwBind {
            src: root.clone(),
            dst: root.clone(),
        }],
        r4_isolation(true, NetworkPolicy::Inherited),
    );
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("mask + inherited network must be rejected");
    assert!(matches!(err, SandboxError::UnsupportedOnHost(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("abstract"), "{message}");
    assert!(message.contains("mask_host_sockets"), "{message}");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p1_3_allowlisted_socket_inside_generic_tree_is_still_rejected() {
    // The allow_sockets list only adjudicates explicit UnixSocketBind pins.
    // A live socket discovered inside a generic directory bind is never
    // allow-bypassed; it needs a later cover or a typed pinned bind.
    let root = r2_scratch("r4-p1-3-allow-generic");
    let sock_dir = root.join("sockets");
    std::fs::create_dir_all(&sock_dir).expect("socket dir");
    let socket_path = sock_dir.join("pg.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind socket in generic tree");

    let mut isolation = r4_isolation(true, NetworkPolicy::LoopbackOnly);
    isolation.socket_mask.allow_sockets = vec![socket_path.clone()];
    let profile = r4_engine_profile(
        "r4-p1-3-allow-generic",
        vec![MountSpec::RwBind {
            src: root.clone(),
            dst: root.clone(),
        }],
        isolation,
    );
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("allow list must not bypass sockets in generic trees");
    assert!(matches!(err, SandboxError::BackendValidation(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("pg.sock"), "{message}");
    assert!(message.contains("generic mounted tree"), "{message}");

    drop(listener);
    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p1_3_new_socket_after_plan_caught_by_prepare_launch() {
    // A socket node created in an audited tree AFTER planning is absent from
    // the recorded known_sockets; prepare_launch's re-walk must refuse.
    let root = r2_scratch("r4-p1-3-new-socket");
    let profile = SandboxProfile {
        kind: SandboxKind::GateScenario,
        name: "r4-p1-3-new-socket".to_string(),
        workdir: None,
        mounts: vec![MountSpec::RwBind {
            src: root.clone(),
            dst: root.clone(),
        }],
        env: EnvPolicy::default(),
        isolation: r4_isolation(true, NetworkPolicy::LoopbackOnly),
        limits: ResourceLimits::default(),
        command: vec!["/bin/true".to_string()],
    };
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("clean tree plans before the socket appears");
    assert_eq!(plan.audited_dirs.len(), 1);

    let new_socket = root.join("new.sock");
    let listener = UnixListener::bind(&new_socket).expect("plant post-plan socket");
    let err = plan
        .prepare_launch()
        .expect_err("a newly appeared socket must abort launch");
    assert!(matches!(err, SandboxError::BackendValidation(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("new Unix socket"), "{message}");
    assert!(message.contains("new.sock"), "{message}");
    assert!(message.contains("after planning"), "{message}");

    drop(listener);
    let _ = std::fs::remove_file(&new_socket);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p1_4_prepare_launch_opens_mask_fds_and_preserves_identity() {
    use std::os::unix::fs::MetadataExt;

    // The R4 P1-4 contract: the host engine-view path and the unified backend
    // share verify_pinned_mounts_list + PreparedLaunch, which opens every
    // MaskFile source read-only, fstat's the open FD against the planned
    // identity and the empty-0444 contract, and carries the FDs alive.
    let mask = TempMaskFile::new();
    let secret_dst = PathBuf::from("/home/owner/.secret-r4");
    let profile = SandboxProfile::engine_view(
        "codex",
        Path::new("/tmp/ws/worker-r4"),
        &[],
        &[(mask.path().to_path_buf(), secret_dst.clone())],
        vec!["codex".into()],
    );
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("engine view plan carries the MaskFile pin");
    assert_eq!(plan.pinned_mounts.len(), 1);
    let pin = &plan.pinned_mounts[0];
    assert_eq!(pin.kind, PinnedMountKind::MaskFile);
    assert_eq!(pin.src, mask.path());
    assert_eq!(pin.dst, secret_dst);

    let live_meta = std::fs::symlink_metadata(mask.path()).expect("lstat mask file");
    assert_eq!(pin.dev, live_meta.dev());
    assert_eq!(pin.ino, live_meta.ino());
    assert_eq!(pin.uid, live_meta.uid());
    assert_eq!(pin.mode, live_meta.mode());
    assert_eq!(pin.mode & 0o7777, 0o444);
    assert_eq!(live_meta.len(), 0);

    let prepared = plan
        .prepare_launch()
        .expect("prepare_launch verifies pins and opens the mask FD");
    let (command, pinned_files) = prepared.into_parts();
    assert_eq!(pinned_files.len(), 1, "the mask File FD is carried");
    let fd_meta = pinned_files[0]
        .metadata()
        .expect("fstat the open pinned mask FD");
    assert_eq!(fd_meta.dev(), pin.dev);
    assert_eq!(fd_meta.ino(), pin.ino);
    assert_eq!(fd_meta.uid(), pin.uid);
    assert_eq!(fd_meta.mode() & 0o7777, 0o444);
    assert_eq!(fd_meta.len(), 0);

    assert_eq!(command.get_program(), OsStr::new("bwrap"));
    let command_args: Vec<OsString> = command.get_args().map(OsStr::to_owned).collect();
    assert!(
        command_args.windows(3).any(|w| {
            w[0] == OsStr::new("--ro-bind")
                && w[1] == mask.path().as_os_str()
                && w[2] == secret_dst.as_os_str()
        }),
        "Command argv must carry the mask triple: {command_args:?}"
    );
    // prepare_launch applies env_clear plus the plan env; this plan has no
    // cgroup wrapper so the plan env map is empty and the Command carries
    // no explicit environment entries.
    let command_envs: Vec<(OsString, Option<OsString>)> = command
        .get_envs()
        .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
        .collect();
    assert!(
        command_envs.is_empty(),
        "cleared command with empty plan env must carry no vars: {command_envs:?}"
    );
}

/// Build an Engine-kind profile with a scratch RwBind and the given env
/// policy; `pids_limit` requests a cgroup v2 plan (TasksMax) so the
/// systemd-run wrapper and outer env tier are compiled.
fn r4_systemd_profile(root: &Path, env: EnvPolicy, pids_limit: bool) -> SandboxProfile {
    SandboxProfile {
        kind: SandboxKind::Engine {
            engine_id: "codex".to_string(),
        },
        name: "r4-p2-2-systemd".to_string(),
        workdir: None,
        mounts: vec![MountSpec::RwBind {
            src: root.to_path_buf(),
            dst: root.to_path_buf(),
        }],
        env,
        isolation: r4_isolation(false, NetworkPolicy::LoopbackOnly),
        limits: if pids_limit {
            ResourceLimits {
                pids_max: Some(128),
                ..ResourceLimits::default()
            }
        } else {
            ResourceLimits::default()
        },
        command: vec!["/bin/true".to_string()],
    }
}

fn r4_systemd_user_env() -> BTreeMap<String, OsString> {
    BTreeMap::from([
        (
            "XDG_RUNTIME_DIR".to_string(),
            OsString::from("/run/user/1000"),
        ),
        (
            "DBUS_SESSION_BUS_ADDRESS".to_string(),
            OsString::from("unix:path=/run/user/1000/bus"),
        ),
        (
            "PATH".to_string(),
            OsString::from("/usr/local/bin:/usr/bin:/bin"),
        ),
    ])
}

#[test]
fn r4_p2_2_systemd_user_env_reaches_outer_only_and_inner_bus_unset() {
    let root = r2_scratch("r4-p2-2-outer");
    let user_env = r4_systemd_user_env();
    let backend = BwrapBackend::default().with_systemd_user_env(user_env.clone());
    let plan = backend
        .plan(&r4_systemd_profile(&root, EnvPolicy::default(), true))
        .expect("a pids limit compiles the systemd-run scope wrapper");

    assert_eq!(plan.program, PathBuf::from("systemd-run"));
    assert_eq!(
        plan.env, user_env,
        "the bus env reaches only the outer launcher"
    );
    assert!(argv_has(&plan.argv, "--user"));
    assert!(argv_has(&plan.argv, "--scope"));
    assert!(
        pair_index(&plan.argv, "--unsetenv", "XDG_RUNTIME_DIR").is_some(),
        "inner bwrap must unset XDG_RUNTIME_DIR: {:?}",
        plan.argv
    );
    assert!(
        pair_index(&plan.argv, "--unsetenv", "DBUS_SESSION_BUS_ADDRESS").is_some(),
        "inner bwrap must unset DBUS_SESSION_BUS_ADDRESS: {:?}",
        plan.argv
    );
    // The outer-only values must not be emitted as inner --setenv words.
    assert!(
        !plan
            .argv
            .windows(2)
            .any(|w| w[0] == OsStr::new("--setenv") && w[1] == OsStr::new("XDG_RUNTIME_DIR")),
        "XDG_RUNTIME_DIR must not be set inside the workload"
    );
    assert!(
        !plan
            .argv
            .windows(2)
            .any(|w| w[0] == OsStr::new("--setenv")
                && w[1] == OsStr::new("DBUS_SESSION_BUS_ADDRESS")),
        "DBUS address must not be set inside the workload"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r4_p2_2_no_cgroup_plan_env_empty_and_no_bus_auto_unset() {
    let root = r2_scratch("r4-p2-2-none");
    let backend = BwrapBackend::default().with_systemd_user_env(r4_systemd_user_env());
    let plan = backend
        .plan(&r4_systemd_profile(&root, EnvPolicy::default(), false))
        .expect("plain bwrap plan without cgroup limits");

    assert_eq!(plan.program, PathBuf::from("bwrap"));
    assert!(
        plan.env.is_empty(),
        "the systemd user env map is only attached to a cgroup wrapper plan"
    );
    assert!(pair_index(&plan.argv, "--unsetenv", "XDG_RUNTIME_DIR").is_none());
    assert!(pair_index(&plan.argv, "--unsetenv", "DBUS_SESSION_BUS_ADDRESS").is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r4_p2_2_clear_env_emits_clearenv_and_skips_auto_unset() {
    let root = r2_scratch("r4-p2-2-clear");
    let env = EnvPolicy {
        clear_env: true,
        ..EnvPolicy::default()
    };
    let backend = BwrapBackend::default().with_systemd_user_env(r4_systemd_user_env());
    let plan = backend
        .plan(&r4_systemd_profile(&root, env, true))
        .expect("clearenv profile with cgroup wrapper");

    assert!(argv_has(&plan.argv, "--clearenv"), "{:?}", plan.argv);
    assert!(pair_index(&plan.argv, "--unsetenv", "XDG_RUNTIME_DIR").is_none());
    assert!(pair_index(&plan.argv, "--unsetenv", "DBUS_SESSION_BUS_ADDRESS").is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r4_p2_2_explicit_vars_suppress_auto_unset_for_that_key() {
    let root = r2_scratch("r4-p2-2-explicit");
    let mut env = EnvPolicy::default();
    env.vars.insert(
        "XDG_RUNTIME_DIR".to_string(),
        OsString::from("/run/user/1000-explicit"),
    );
    let backend = BwrapBackend::default().with_systemd_user_env(r4_systemd_user_env());
    let plan = backend
        .plan(&r4_systemd_profile(&root, env, true))
        .expect("explicit XDG var profile plans");

    assert!(
        triple_index(
            &plan.argv,
            "--setenv",
            "XDG_RUNTIME_DIR",
            "/run/user/1000-explicit"
        )
        .is_some(),
        "the explicit value must be emitted: {:?}",
        plan.argv
    );
    assert!(
        pair_index(&plan.argv, "--unsetenv", "XDG_RUNTIME_DIR").is_none(),
        "an explicit --setenv wins over the automatic bus unset"
    );
    assert!(
        pair_index(&plan.argv, "--unsetenv", "DBUS_SESSION_BUS_ADDRESS").is_some(),
        "the other bus key is still auto-unset"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r4_p2_2_systemd_user_env_rejects_disallowed_key_and_nul_value() {
    let root = r2_scratch("r4-p2-2-bad-env");

    let bad_key = BTreeMap::from([("EVIL_TOKEN".to_string(), OsString::from("x"))]);
    let backend = BwrapBackend::default().with_systemd_user_env(bad_key);
    let err = backend
        .plan(&r4_systemd_profile(&root, EnvPolicy::default(), true))
        .expect_err("a non-allowlisted systemd env key must be rejected");
    assert!(matches!(err, SandboxError::InvalidPath { .. }), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("not allowed"), "{message}");
    assert!(message.contains("EVIL_TOKEN"), "{message}");

    let nul_value = BTreeMap::from([(
        "PATH".to_string(),
        OsString::from_vec(b"/usr/bin\x00evil".to_vec()),
    )]);
    let backend = BwrapBackend::default().with_systemd_user_env(nul_value);
    let err = backend
        .plan(&r4_systemd_profile(&root, EnvPolicy::default(), true))
        .expect_err("a NUL-containing systemd env value must be rejected");
    assert!(matches!(err, SandboxError::SecretEnvLeak { .. }), "{err:?}");

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn r4_p2_3_gate_build_preserves_non_utf8_rustup_home_bytes() {
    // P2-3: a rustup home whose directory name contains raw non-UTF-8 bytes
    // must survive gate_build validation and reach the native argv
    // `--setenv RUSTUP_HOME <raw bytes>` unchanged (no lossy String round
    // trip). The bind itself is a descendant of the `/tmp` shield, which is
    // the intended stacked sub-path shape.
    let root = r2_scratch("r4-p2-3-raw-rustup");
    let raw_name = OsString::from_vec(b"rustup-\xff".to_vec());
    let raw_rustup = root.join(PathBuf::from(raw_name));
    std::fs::create_dir_all(&raw_rustup).expect("raw-byte rustup home directory");

    let profile = SandboxProfile::gate_build(
        Path::new("/tmp/gate/candidate"),
        Path::new("/home/owner"),
        &[],
        Path::new("/home/owner/.cargo/registry"),
        &raw_rustup,
        vec!["cargo".into(), "test".into()],
    )
    .expect("gate_build accepts the raw-byte rustup home");

    let profile_value = profile
        .env
        .vars
        .get("RUSTUP_HOME")
        .expect("RUSTUP_HOME is populated");
    assert_eq!(
        profile_value.as_os_str().as_encoded_bytes(),
        raw_rustup.as_os_str().as_encoded_bytes()
    );

    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("gate plan with the raw-byte rustup home");
    let setenv_window = plan
        .argv
        .windows(3)
        .find(|w| w[0] == OsStr::new("--setenv") && w[1] == OsStr::new("RUSTUP_HOME"))
        .expect("RUSTUP_HOME --setenv window in argv");
    assert_eq!(
        setenv_window[2].as_os_str().as_encoded_bytes(),
        raw_rustup.as_os_str().as_encoded_bytes(),
        "raw RUSTUP_HOME bytes must reach the OsString argv unchanged"
    );

    let _ = std::fs::remove_dir_all(&root);
}
