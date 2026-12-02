#![cfg(test)]

use super::{
    AgyBrain, AgyDataDir, AgyWorkerHome, BwrapView, EnginePaths, EngineViews, ViewConfig,
    ViewEngine, lookup,
};
use std::ffi::{OsStr, OsString};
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
    for id in ["agy", "claude", "codex"] {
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

    cfg.engines.disable_agy_brain_isolation();
    assert!(!cfg.engines.isolates_agy_brain());
    assert!(cfg.engines.isolates_workers(ViewEngine::Agy));

    let dirs: Vec<(ViewEngine, &Path)> = cfg.engines.data_dirs().collect();
    assert_eq!(
        dirs,
        vec![
            (ViewEngine::Agy, Path::new("/data01/agy")),
            (ViewEngine::Codex, Path::new("/data01/codex")),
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

/// Extract the ordered mount-flag stream from bwrap words: every mount flag
/// together with its arguments, in emission order. Isolation flags, env
/// flags, `--chdir`, and the `--`/command tail are excluded so the native
/// `BwrapView` stream can be compared against a re-planned
/// `spawn_sandbox::BwrapBackend` argv even though the two planners place
/// non-mount flags differently.
///
/// Generic over the word storage: the native planner uses `Vec<String>` while
/// the unified `ExecutionPlan.argv` is `Vec<OsString>` (R2 P1-3). All fixture
/// paths here are UTF-8, so the extracted stream is rendered as `String`.
fn mount_stream<W: AsRef<OsStr>>(words: &[W]) -> Vec<String> {
    let mut stream = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let word = words[i].as_ref();
        let arity = match word.to_str() {
            Some("--ro-bind" | "--ro-bind-try" | "--bind" | "--symlink") => 2,
            Some("--dir" | "--remount-ro" | "--tmpfs" | "--dev" | "--proc" | "--size") => 1,
            _ => {
                i += 1;
                continue;
            }
        };
        stream.push(word.to_string_lossy().into_owned());
        for arg in &words[i + 1..=i + arity] {
            stream.push(arg.as_ref().to_string_lossy().into_owned());
        }
        i += 1 + arity;
    }
    stream
}

/// A codex-only view fixture (it creates only the codex engine home, never a
/// sibling-engine tree) with a fresh scratch home, workspace, runtime dir, and
/// codex engine home. `canonical` sets `canonical_workspace` (pass a unique
/// nonexistent path such as
/// `format!("/spawn-test-missing-canonical-root-{}", process::id())` for the
/// missing-target root mirror); `secret_file` is written and registered as an
/// extra file mask.
fn codex_fixture(
    scratch: &crate::Scratch,
    canonical: Option<PathBuf>,
    secret_file: Option<&Path>,
) -> (BwrapView, PathBuf, PathBuf) {
    let home = scratch.join("home");
    let workspace = scratch.join("ws");
    let codex_home = home.join(".codex");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&codex_home).expect("codex home");
    let runtime = scratch.join("run");
    std::fs::create_dir_all(&runtime).expect("runtime");
    let mut extra_files = Vec::new();
    if let Some(secret) = secret_file {
        if let Some(parent) = secret.parent() {
            std::fs::create_dir_all(parent).expect("secret parent");
        }
        std::fs::write(secret, "mask-me-not-the-empty-file").expect("secret file");
        extra_files.push(secret.to_path_buf());
    }
    let config = ViewConfig {
        home,
        xdg_config_home: None,
        xdg_state_home: None,
        runtime_dir: runtime.clone(),
        host_directories: Vec::new(),
        loop_dirs: Vec::new(),
        extra_files,
        host_tmpdir: None,
        private_dir: runtime.join("spawn-engine-view-test"),
        canonical_workspace: canonical,
        home_isolation: super::HomeIsolation::Blacklist,
        extra_mounts: Vec::new(),
        inherit_host: super::HostInheritMode::Off,
        inherit_host_paths: Vec::new(),
        engines: EngineViews::default(),
        path_env: None,
        container_env: None,
    };
    let view = BwrapView {
        program: PathBuf::from("/usr/bin/bwrap"),
        config,
    };
    (view, workspace, codex_home)
}

/// Isolation policy containing only flags the unified bwrap planner compiles
/// into argv (PID/parent-death, inherited netns, no userns map).
fn compatible_isolation() -> spawn_sandbox::IsolationPolicy {
    use spawn_sandbox::{LandlockPolicy, NetworkPolicy, SeccompProfile, UserNamespacePolicy};
    spawn_sandbox::IsolationPolicy {
        unshare_pid: true,
        die_with_parent: true,
        userns: UserNamespacePolicy::Disabled,
        network: NetworkPolicy::Inherited,
        landlock: LandlockPolicy::default(),
        seccomp: SeccompProfile::Disabled,
        socket_mask: spawn_sandbox::SocketMaskPolicy::default(),
        undumpable: false,
        // The interactive Herdr engine view must stay in the pane's foreground
        // process group (module docs): `--new-session` would make
        // `agent.get` answer `agent_not_found`.
        new_session: false,
    }
}

#[test]
fn p1_5_missing_canonical_workspace_mount_stream_round_trips_exactly_in_order() {
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::{BwrapBackend, ResourceLimits, SandboxBackend};

    let scratch = crate::Scratch::new("spawn-view-p15-mirror-roundtrip");
    // R2 P2-4: use a unique, guaranteed-missing canonical root instead of the
    // generic `/workspace` spelling, which may exist as a real directory on
    // some CI/host images and would change the mirror branch under test.
    let missing_canonical_root = PathBuf::from(format!(
        "/spawn-test-missing-canonical-root-{}",
        std::process::id()
    ));
    assert!(
        !missing_canonical_root.exists(),
        "the dynamic missing canonical root must not exist on the host"
    );
    let (view, workspace, codex_home) =
        codex_fixture(&scratch, Some(missing_canonical_root.clone()), None);
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: Some("w-p15"),
        exit_file: None,
    };

    // The native planner mirrors `/` to make room for the missing canonical
    // `/workspace`; that mirror emits all three P1-5 variants.
    let native = view.plan(&launch).expect("native mirror plan");
    let native_stream = mount_stream(&native.words);
    for flag in ["--ro-bind-try", "--dir", "--remount-ro"] {
        assert!(
            native_stream.iter().any(|word| word == flag),
            "native mirror stream must contain {flag}: {native_stream:?}"
        );
    }
    // The fixture is codex-only: it materializes only `~/.codex`, so the
    // native mount stream carries no sibling-engine driver or home refs.

    // Convert the native words into the unified profile and re-plan. The
    // parser must preserve RoBindTry/Dir/RemountRo as distinct variants.
    let profile = view
        .sandbox_profile(
            &launch,
            vec!["codex".to_string(), "--version".to_string()],
            compatible_isolation(),
            ResourceLimits::default(),
        )
        .expect("profile conversion preserves every mount variant");
    assert_eq!(
        profile.kind,
        spawn_sandbox::SandboxKind::Engine {
            engine_id: "codex".to_string()
        }
    );
    assert_eq!(
        profile.workdir.as_deref(),
        Some(missing_canonical_root.as_path())
    );
    assert!(
        profile
            .mounts
            .iter()
            .any(|m| matches!(m, spawn_sandbox::MountSpec::RoBindTry { .. })),
        "RoBindTry must survive parsing as its own variant"
    );
    assert!(
        profile
            .mounts
            .iter()
            .any(|m| matches!(m, spawn_sandbox::MountSpec::Dir { .. })),
        "--dir must survive parsing as MountSpec::Dir"
    );
    assert!(
        profile
            .mounts
            .iter()
            .any(|m| matches!(m, spawn_sandbox::MountSpec::RemountRo { .. })),
        "--remount-ro must survive parsing as MountSpec::RemountRo"
    );

    let replan = BwrapBackend::default()
        .plan(&profile)
        .expect("re-plan from converted mirror profile");
    let replan_stream = mount_stream(&replan.argv);
    assert_eq!(
        native_stream, replan_stream,
        "the re-planned mount stream must equal the native BwrapView stream \
         word-for-word and in order"
    );
}

#[test]
fn p1_3_engine_view_mask_file_round_trips_through_strict_real_file_validation() {
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::{BwrapBackend, ResourceLimits, SandboxBackend};

    let scratch = crate::Scratch::new("spawn-view-mask-roundtrip");
    let secret = scratch.join("home").join(".pgpass");
    let (view, workspace, codex_home) = codex_fixture(&scratch, None, Some(&secret));
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: None,
        exit_file: None,
    };

    let native = view.plan(&launch).expect("native mask plan");
    // The view materializes its private 0444 empty regular file and binds it
    // over the secret `.pgpass`.
    let empty = view.empty_file().expect("view empty mask file");
    assert!(empty.is_file());
    let empty_word = empty.display().to_string();
    assert!(
        native
            .words
            .windows(3)
            .any(|w| { w[0] == "--ro-bind" && w[1] == empty_word && w[2].ends_with(".pgpass") }),
        "native words must bind the real empty file over .pgpass: {:?}",
        native.words
    );

    let profile = view
        .sandbox_profile(
            &launch,
            vec!["codex".to_string()],
            compatible_isolation(),
            ResourceLimits::default(),
        )
        .expect("mask profile conversion");
    assert!(
        profile
            .mounts
            .iter()
            .any(|m| matches!(m, spawn_sandbox::MountSpec::MaskFile { .. })),
        "the mask --ro-bind must classify as MountSpec::MaskFile"
    );

    // The unified planner's strict MaskFile validation stats the real 0444
    // file and accepts it (no /dev/null/symlink/FIFO shortcut).
    let plan = BwrapBackend::default()
        .plan(&profile)
        .expect("re-plan validates the real 0444 mask file");
    let stream = mount_stream(&plan.argv);
    assert!(
        stream
            .windows(3)
            .any(|w| { w[0] == "--ro-bind" && w[1] == empty_word && w[2].ends_with(".pgpass") }),
        "re-planned stream must carry the same mask triple: {stream:?}"
    );
}

#[test]
fn r1_strict_isolation_and_microvm_plan_fail_closed() {
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::{
        BwrapBackend, IsolationPolicy, LandlockPolicy, LandlockRule, MicroVmBackend, MicroVmConfig,
        NetworkPolicy, ResourceLimits, RootfsMode, SandboxBackend, SandboxError, SeccompProfile,
        UserNamespacePolicy, VmHypervisor,
    };

    let scratch = crate::Scratch::new("spawn-view-r1-fail-closed");
    let (view, workspace, engine_home) = super::view_in(&scratch);
    let launch = ViewedLaunch {
        engine: "agy",
        workspace: &workspace.display().to_string(),
        engine_home: &engine_home.display().to_string(),
        worker_id: Some("w-r1"),
        exit_file: None,
    };

    // The old fixture asked for Landlock + strict seccomp + relay net +
    // undumpable; under the R1 contract the bwrap planner must reject that
    // instead of emitting notes-only claims.
    let strict = IsolationPolicy {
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
    };
    let profile = view
        .sandbox_profile(
            &launch,
            vec!["agy".to_string(), "--version".to_string()],
            strict,
            ResourceLimits {
                memory_max_bytes: Some(2 * 1024 * 1024 * 1024),
                pids_max: Some(128),
                ..ResourceLimits::default()
            },
        )
        .expect("strict profile conversion");
    let err = BwrapBackend::default()
        .plan(&profile)
        .expect_err("unenforced strict controls must fail closed");
    assert!(
        matches!(err, SandboxError::UnsupportedOnHost(_)),
        "expected UnsupportedOnHost, got {err:?}"
    );

    // MicroVM planning is fail-closed until config-file + guest handoff exist;
    // the corrected Firecracker bundle still carries the vsock UDS path and no
    // bogus top-level command.
    let vm = MicroVmBackend {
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
            vsock_uds_path: PathBuf::from("/tmp/spawn-view-r1/vsock.sock"),
        },
    };
    let vm_err = vm
        .plan(&profile)
        .expect_err("microVM plan must fail closed");
    assert!(
        matches!(vm_err, SandboxError::UnsupportedOnHost(_)),
        "expected UnsupportedOnHost, got {vm_err:?}"
    );
    let bundle = vm
        .build_firecracker_config(&profile)
        .expect("firecracker bundle builds for the tested config");
    assert_eq!(bundle.config["vsock"]["vsock_id"], "1");
    assert_eq!(bundle.config["vsock"]["guest_cid"], 22);
    assert_eq!(
        bundle.config["vsock"]["uds_path"],
        "/tmp/spawn-view-r1/vsock.sock"
    );
    assert!(
        bundle.config.get("command").is_none(),
        "top-level Firecracker command key must be absent"
    );
    assert_eq!(bundle.guest_command, vec!["agy", "--version"]);
}

#[cfg(unix)]
#[test]
fn r3_p1_5_native_plan_preserves_non_utf8_program_and_strict_plan_rejects_it() {
    use spawn_core::port::{EngineView, ViewedLaunch};
    use spawn_sandbox::ResourceLimits;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;

    let scratch = crate::Scratch::new("spawn-view-r3-raw-program");
    let bin_dir = scratch.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let raw_name = std::ffi::OsString::from_vec(b"bwrap-\xff".to_vec());
    let raw_program = bin_dir.join(PathBuf::from(raw_name));
    std::fs::write(&raw_program, "#!/bin/sh\nexit 0\n").expect("write raw-named program");
    std::fs::set_permissions(&raw_program, std::fs::Permissions::from_mode(0o755))
        .expect("chmod raw program");

    let (mut view, workspace, codex_home) = codex_fixture(&scratch, None, None);
    view.program = raw_program.clone();
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: Some("w-r3-raw"),
        exit_file: None,
    };

    // The native plan carries the raw program bytes as argv[0].
    let native = view
        .plan_native(&launch)
        .expect("native plan keeps raw program");
    assert_eq!(
        native.argv[0].as_os_str().as_encoded_bytes(),
        raw_program.as_os_str().as_encoded_bytes()
    );

    // The profile parser works on native OsStrings and keeps the command.
    let profile = view
        .sandbox_profile(
            &launch,
            vec!["codex".to_string()],
            compatible_isolation(),
            ResourceLimits::default(),
        )
        .expect("profile parses raw argv");
    assert_eq!(profile.command, vec!["codex"]);

    // The legacy strict String projection and the EngineView::wrap path both
    // fail closed with the explicit non-UTF-8 diagnostic instead of lossy
    // rounding.
    let plan_err = view
        .plan(&launch)
        .expect_err("strict plan rejects non-UTF-8");
    assert!(plan_err.contains("non-UTF-8"), "{plan_err}");
    let wrap_err = view.wrap(&launch).expect_err("wrap rejects raw bytes");
    assert!(wrap_err.contains("non-UTF-8"), "{wrap_err}");
}

#[cfg(unix)]
#[test]
fn r3_p1_5_native_mirror_preserves_non_utf8_symlink_target() {
    // Codex R4 P2-4: the mirror raw-byte contract must be provable on ANY
    // Unix host with no host-specific absolute paths. A crate::Scratch under
    // the temp dir holds a `mirror-root` parent containing a raw-byte
    // symlink and a missing canonical target leaf; calling the mirror
    // emitter directly and parsing its OsString words back through
    // parse_bwrap_os_args proves the raw symlink target survives natively.
    use spawn_sandbox::MountSpec;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let scratch = crate::Scratch::new("spawn-view-r4-raw-symlink");
    let base = std::fs::canonicalize(scratch.path()).expect("canonicalize scratch");
    let mirror_root = base.join("mirror-root");
    std::fs::create_dir_all(&mirror_root).expect("mirror root");
    let missing_canonical = mirror_root.join("missing-canonical-r4");
    assert!(!missing_canonical.exists());

    let raw_target = OsString::from_vec(b"raw-target-\xff".to_vec());
    let raw_bytes: Vec<u8> = raw_target.as_encoded_bytes().to_vec();
    let raw_link = mirror_root.join("raw-link");
    std::os::unix::fs::symlink(PathBuf::from(raw_target), &raw_link).expect("raw-byte symlink");

    // The parser skips words[0] as the program binary, so prepend a dummy.
    let mut words = vec![OsString::from("bwrap")];
    super::super::mirror::emit_root_mirror_for_target(&mut words, &missing_canonical)
        .expect("root mirror emission for the missing canonical target");

    let (mounts, _vars, _unset, _workdir) =
        super::super::launch::parse_bwrap_os_args(&words, &[], Path::new("/unused-workdir"))
            .expect("parse the native mirror words");
    let parsed_target = mounts
        .iter()
        .find_map(|m| match m {
            MountSpec::Symlink { target, link } if link == &raw_link => Some(target.clone()),
            _ => None,
        })
        .expect("the raw symlink is emitted and parsed as MountSpec::Symlink");
    assert_eq!(
        parsed_target.as_os_str().as_encoded_bytes(),
        raw_bytes.as_slice(),
        "non-UTF-8 symlink target bytes must survive mirror -> OsString argv -> parser"
    );
}

#[cfg(unix)]
#[test]
fn r4_p1_4_host_plan_carries_and_verifies_mask_pins() {
    // Codex R4 P1-4: the spawn-host native and strict plans must carry the
    // identity pins of the shared 0444 empty mask file, and the legacy
    // String `plan()` path must re-verify them (verify_pinned_mounts_list)
    // before returning the words.
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::PinnedMountKind;
    use std::os::unix::fs::MetadataExt;

    let scratch = crate::Scratch::new("spawn-view-r4-p1-4-pins");
    // A regular extra file directly under the fixture home (not nested under
    // the codex engine home that is itself directory-masked/pruned).
    let secret = scratch.join("home").join(".r4-p1-4-pin-secret");
    let (view, workspace, codex_home) = codex_fixture(&scratch, None, Some(&secret));
    // Codex R5 P2-6: `targets_for` resolves extra-file targets through
    // `paths::resolve` (canonicalizing existing paths), so `p.dst` and the
    // emitted mask word use the canonical spelling. The expectation must be
    // canonicalized too — otherwise hosts whose temp directory has a symlink
    // parent (e.g. macOS `/var -> /private/var`, `TMPDIR=/var/folders/...`)
    // fail the raw-string comparison even though the plan is correct.
    let secret_expected = std::fs::canonicalize(&secret).unwrap_or_else(|_| secret.clone());
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: None,
        exit_file: None,
    };

    let native = view
        .plan_native(&launch)
        .expect("native plan carries mask pins");
    assert!(
        !native.pinned_mounts.is_empty(),
        "the extra file must produce a pin"
    );
    let pin = native
        .pinned_mounts
        .iter()
        .find(|p| p.dst == secret_expected)
        .expect("a MaskFile pin for the canonical secret destination");
    assert_eq!(pin.kind, PinnedMountKind::MaskFile);

    let empty = view.empty_file().expect("shared 0444 empty mask file");
    let meta = std::fs::symlink_metadata(&empty).expect("lstat empty mask file");
    assert_eq!(pin.src, empty);
    assert_eq!(pin.dev, meta.dev());
    assert_eq!(pin.ino, meta.ino());
    assert_eq!(pin.uid, meta.uid());
    assert_eq!(pin.mode, meta.mode());
    assert_eq!(pin.mode & 0o7777, 0o444);
    assert_eq!(meta.len(), 0);

    // The strict UTF-8 plan projects the same pins and verifies them.
    let plan = view
        .plan(&launch)
        .expect("strict plan re-verifies the pinned mask identity");
    assert_eq!(plan.pinned_mounts, native.pinned_mounts);
    let empty_word = empty.display().to_string();
    let secret_word = secret_expected.display().to_string();
    assert!(
        plan.words
            .windows(3)
            .any(|w| { w[0] == "--ro-bind" && w[1] == empty_word && w[2] == secret_word }),
        "strict words must carry the mask triple: {:?}",
        plan.words
    );
}

#[cfg(unix)]
#[test]
fn r4_p2_3_parse_bwrap_os_args_preserves_raw_env_bytes() {
    // Codex R4 P2-3: --setenv VALUES stay raw OsString bytes through the
    // host parser into EnvPolicy.vars; only keys are strict UTF-8.
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let raw_tmp = OsString::from_vec(b"/tmp/raw-\xff".to_vec());
    let raw_runtime = OsString::from_vec(b"/run/user/\xff".to_vec());
    let words = vec![
        OsString::from("bwrap"),
        OsString::from("--setenv"),
        OsString::from("TMPDIR"),
        raw_tmp.clone(),
        OsString::from("--setenv"),
        OsString::from("XDG_RUNTIME_DIR"),
        raw_runtime.clone(),
        OsString::from("--"),
    ];
    let (mounts, vars, unset_vars, workdir) =
        super::super::launch::parse_bwrap_os_args(&words, &[], Path::new("/unused-workdir"))
            .expect("raw env values parse as OsString");
    assert!(mounts.is_empty());
    assert!(unset_vars.is_empty());
    assert_eq!(workdir, Some(PathBuf::from("/unused-workdir")));
    assert_eq!(
        vars["TMPDIR"].as_os_str().as_encoded_bytes(),
        b"/tmp/raw-\xff"
    );
    assert_eq!(
        vars["XDG_RUNTIME_DIR"].as_os_str().as_encoded_bytes(),
        b"/run/user/\xff"
    );

    // A non-UTF-8 --setenv key hits the strict key boundary.
    let bad_key = vec![
        OsString::from("bwrap"),
        OsString::from("--setenv"),
        OsString::from_vec(b"BAD-\xff-KEY".to_vec()),
        OsString::from("value"),
    ];
    let err = super::super::launch::parse_bwrap_os_args(&bad_key, &[], Path::new("/unused"))
        .expect_err("non-UTF-8 setenv key must be rejected");
    assert!(err.contains("non-UTF-8"), "{err}");

    // A non-UTF-8 --unsetenv key is rejected at the same boundary.
    let bad_unset = vec![
        OsString::from("bwrap"),
        OsString::from("--unsetenv"),
        OsString::from_vec(b"UNSET-\xff".to_vec()),
    ];
    let err = super::super::launch::parse_bwrap_os_args(&bad_unset, &[], Path::new("/unused"))
        .expect_err("non-UTF-8 unsetenv key must be rejected");
    assert!(err.contains("non-UTF-8"), "{err}");
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // test-only capability/override resolution
fn r5_host_resolve_bwrap() -> Option<PathBuf> {
    fn executable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    if let Ok(custom) = std::env::var("SPAWN_R5_BWRAP") {
        let candidate = PathBuf::from(custom);
        if executable(&candidate) {
            return Some(candidate);
        }
    }
    let codex_bwrap = PathBuf::from("/home/tiger/.local/bin/bwrap");
    if executable(&codex_bwrap) {
        return Some(codex_bwrap);
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in path_env.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join("bwrap");
            if executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Unique nonce for one host R5 execution run (marker strings must not
/// collide across parallel test threads or repeated runs).
#[cfg(unix)]
fn r5_host_nonce(label: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{label}-{}-{}-{}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(unix)]
#[test]
fn r5_p2_6_symlinked_parent_pin_dst_is_canonical() {
    // Codex R5 P2-6: when the secret path traverses a symlinked parent (the
    // Linux analogue of macOS `TMPDIR=/var/folders/...` with `/var ->
    // /private/var`), the host planner resolves extra-file targets through
    // `paths::resolve` and the MaskFile pin destination MUST be the canonical
    // spelling while the raw spelling differs. The strict plan path must
    // verify the pins and emit the canonical mask triple.
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::PinnedMountKind;

    let scratch = crate::Scratch::new("spawn-view-r5-p2-6-symlink-parent");
    let real_parent = scratch.join("real-parent");
    std::fs::create_dir_all(&real_parent).expect("real parent dir");
    let sym_parent = scratch.join("sym-parent");
    std::os::unix::fs::symlink(&real_parent, &sym_parent).expect("symlinked parent");
    let secret = sym_parent.join("r5-p2-6-secret");

    let (view, workspace, codex_home) = codex_fixture(&scratch, None, Some(&secret));
    let canonical_secret = std::fs::canonicalize(&secret).expect("canonicalize the secret");
    assert_ne!(
        secret, canonical_secret,
        "the fixture secret must actually traverse the symlinked parent"
    );
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: None,
        exit_file: None,
    };

    let native = view
        .plan_native(&launch)
        .expect("native plan with a symlinked-parent secret");
    let pin = native
        .pinned_mounts
        .iter()
        .find(|p| p.kind == PinnedMountKind::MaskFile && p.dst == canonical_secret)
        .expect("a MaskFile pin whose dst is the canonical secret path");
    assert!(
        native.pinned_mounts.iter().all(|p| p.dst != secret),
        "no pin may carry the un-canonicalized symlink spelling: {:?}",
        native.pinned_mounts
    );

    let plan = view
        .plan(&launch)
        .expect("the strict plan re-verifies the canonical pins");
    let empty_word = pin.src.display().to_string();
    let secret_word = canonical_secret.display().to_string();
    assert!(
        plan.words
            .windows(3)
            .any(|w| { w[0] == "--ro-bind" && w[1] == empty_word && w[2] == secret_word }),
        "strict words must carry the canonical mask triple: {:?}",
        plan.words
    );
}

/// Codex R11 F1/F7: assert a mask-bearing host `PreparedLaunch` runs through
/// the trusted ABSOLUTE Perl/Python per-fd trampoline (never the R10
/// `/bin/sh` shared-fd shell) and return `(interpreter_basename, script)`.
///
/// The argument layouts mirror `spawn_sandbox::backend`'s production
/// constants: Perl is `<perl> -e <script> <esc_prefix> <k> <prog> <argv...>`
/// and Python is `<python3> -I -S -c <script> <esc_prefix> <k> <prog>
/// <argv...>`. The script must synthesize one `/dev/null` character-device fd
/// per ordinal (`3..3+k-1`), clear CLOEXEC, and exec the resolved bwrap with
/// the spliced argv; the obsolete `exec 3</dev/null` dash shape is gone.
#[cfg(unix)]
fn r11_host_assert_trampoline_shape(prepared: &spawn_sandbox::PreparedLaunch) -> (String, String) {
    let command = prepared.command();
    let interpreter = Path::new(command.get_program());
    assert!(
        interpreter.is_absolute(),
        "mask trampoline interpreter must be an absolute trusted path: {interpreter:?}"
    );
    let name = interpreter
        .file_name()
        .and_then(|name| name.to_str())
        .expect("mask trampoline interpreter has a file name")
        .to_owned();
    let args: Vec<OsString> = command.get_args().map(OsStr::to_owned).collect();
    let script = match name.as_str() {
        "perl" => {
            assert_eq!(
                args[0],
                OsStr::new("-e"),
                "Perl trampoline uses `-e`: {args:?}"
            );
            args[1].to_string_lossy().into_owned()
        }
        "python3" => {
            assert_eq!(
                args[0],
                OsStr::new("-I"),
                "Python trampoline uses `-I`: {args:?}"
            );
            assert_eq!(
                args[1],
                OsStr::new("-S"),
                "Python trampoline uses `-S`: {args:?}"
            );
            assert_eq!(
                args[2],
                OsStr::new("-c"),
                "Python trampoline uses `-c`: {args:?}"
            );
            args[3].to_string_lossy().into_owned()
        }
        other => panic!("unexpected mask trampoline interpreter basename: {other}"),
    };
    if name == "perl" {
        assert!(
            script.contains("for my $fd (3 .. 3 + $k - 1)"),
            "Perl trampoline synthesizes per-ordinal fds: {script}"
        );
        assert!(
            script.contains("POSIX::open(\"/dev/null\", O_RDONLY)")
                && script.contains("S_ISCHR($st[2])")
                && script.contains("POSIX::dup2($o, $fd)")
                && script.contains("fcntl($fh, F_SETFD, 0)"),
            "Perl trampoline opens/verifies/aligns/unclexes each fd: {script}"
        );
        assert!(
            script.contains("length($prog) or POSIX::_exit(127)")
                && script.contains("exec { $prog } $prog, @ARGV"),
            "Perl trampoline maps empty prog to 127 and execs the target: {script}"
        );
    } else {
        assert!(
            script.contains("for fd in range(3, 3 + k):"),
            "Python trampoline synthesizes per-ordinal fds: {script}"
        );
        assert!(
            script.contains("os.fstat(o)")
                && script.contains("stat.S_ISCHR(st.st_mode)")
                && script.contains("os.dup2(o, fd)")
                && script.contains("os.set_inheritable(fd, True)"),
            "Python trampoline opens/verifies/aligns/inherits each fd: {script}"
        );
        assert!(
            script.contains("if not prog:")
                && script.contains("os._exit(127)")
                && script.contains("allowed_keys")
                && script.contains(
                    "clean_env = {key: value for key, value in os.environb.items() if key in allowed_keys}"
                )
                && script.contains("os.execve(prog, [prog] + args, clean_env)"),
            "Python trampoline maps empty prog to 127 and execve the target with the \
             allowlist-filtered env (Codex R12 P1-2): {script}"
        );
    }
    assert!(
        !script.contains("exec 3</dev/null"),
        "the R10 shared-shell `exec 3</dev/null` shape must be gone: {script}"
    );
    (name, script)
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)] // host BwrapView prepare_launch FD-pin real-exec proof with tamper/verify
fn r5_p1_1_bwrap_view_prepare_launch_fd_pin_real_exec() {
    // Codex R5 P1-1 host half (updated Codex R11 F1): `BwrapView::prepare_launch`
    // (the spawn-host API over `spawn_sandbox::PreparedLaunch`) returns a
    // PreparedLaunch whose MaskFile slot is rewritten to
    // `--perms 0444 --ro-bind-data 3 <canonical-secret-dst>`; for the single
    // mask pin the ordinal-0 deterministic child fd is 3, synthesized inside a
    // trusted absolute Perl/Python trampoline (the R11 per-ordinal design uses
    // fds `3..3+K-1`; the R10 `/bin/sh` shared `exec 3</dev/null` shell is
    // gone because dash 0.5.10 cannot parse multi-digit fd prefixes). The
    // parent process retains no mask descriptor (the prepare-time verification
    // File is dropped). AFTER prepare_launch returns we unlink/replace the
    // shared host mask source; the post-replace identity re-check fails closed,
    // and the REAL nested bwrap still materializes the empty 0444 mask at the
    // engine-view secret destination (byte-identical to the contracted empty
    // mask) and never sees the replacement marker.
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::PinnedMountKind;
    use std::ffi::OsString;

    let Some(bwrap) = r5_host_resolve_bwrap() else {
        eprintln!("R5_HOST_P1_1_SKIP: no executable bwrap found");
        return;
    };
    eprintln!("R5_HOST_P1_1_REAL_BWRAP={}", bwrap.display());

    let scratch = crate::Scratch::new("spawn-view-r5-p1-1-fd-pin");
    let secret = scratch.join("home").join(".r5-p1-1-fd-pin-secret");
    let (mut view, workspace, codex_home) = codex_fixture(&scratch, None, Some(&secret));
    view.program = bwrap.clone();
    let secret_canonical = std::fs::canonicalize(&secret).expect("secret exists after fixture");
    let nonce = r5_host_nonce("hp11");
    let marker = format!("R5-HOST-SECRET-REPLACEMENT-{nonce}\n");

    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: Some("w-r5-host-p1-1"),
        exit_file: None,
    };

    let mut prepared = view
        .prepare_launch(&launch)
        .expect("BwrapView::prepare_launch builds the FD-pinned command");

    // Codex R11 F1: inspect the spliced native argv in plan coordinates
    // (`target_args`); `command()` is the trusted absolute Perl/Python
    // per-fd trampoline whose args carry the `-e/-c <script> <esc> <k> <prog>`
    // prefix before the target argv.
    assert_eq!(prepared.pinned_mask_count(), 1);
    let (trampoline_kind, _trampoline_script) = r11_host_assert_trampoline_shape(&prepared);
    let args: Vec<OsString> = prepared.target_args().to_vec();
    let window = args
        .windows(5)
        .find(|w| {
            w[0] == OsStr::new("--perms")
                && w[1] == OsStr::new("0444")
                && w[2] == OsStr::new("--ro-bind-data")
                && w[4] == secret_canonical.as_os_str()
        })
        .expect("host argv must carry --perms 0444 --ro-bind-data 3 <canonical secret dst>");
    let fd_token = window[3].clone();
    assert_eq!(
        fd_token,
        OsStr::new("3"),
        "R11 F1: the ordinal-0 host mask window uses deterministic fd token 3"
    );
    eprintln!(
        "R5_HOST_P1_1_RO_BIND_DATA_FD={} trampoline={trampoline_kind} (per-ordinal fd)",
        fd_token.to_string_lossy()
    );

    // Read the pin identity/source through a fresh native plan before
    // tampering; `empty_file()` is idempotent when the shared mask is sound.
    let native = view
        .plan_native(&launch)
        .expect("re-plan to read the pin identity");
    let pin = native
        .pinned_mounts
        .iter()
        .find(|p| p.kind == PinnedMountKind::MaskFile && p.dst == secret_canonical)
        .expect("the host secret produces one MaskFile pin");
    let mask_src = pin.src.clone();
    assert_eq!(pin.mode & 0o7777, 0o444);

    // Tamper the shared host mask source after prepare verified the pin.
    // Under R11 the parent retains no mask descriptor; the child synthesizes
    // the mask from the trampoline's ordinal-0 fd 3 -> /dev/null (the
    // MaskFile contract is an empty 0444 regular file), so the replacement
    // marker cannot reach the sandbox. The identity re-check still fails
    // closed.
    std::fs::remove_file(&mask_src).expect("unlink the shared host empty mask");
    std::fs::write(&mask_src, &marker).expect("replace the host mask path with a marker");
    assert_eq!(
        std::fs::read_to_string(&mask_src).expect("replacement readable"),
        marker,
        "the host mask path really carries the replacement marker"
    );
    let recheck = spawn_sandbox::verify_pinned_mounts_list(&native.pinned_mounts);
    assert!(
        recheck.is_err(),
        "post-replace host pin identity re-verification must fail closed: {recheck:?}"
    );

    // Codex R11 F1: PreparedLaunch exposes no retained mask Files — the
    // prepare-time verification descriptor is dropped before return and the
    // child mask descriptors are the trampoline's per-ordinal fds
    // (ordinal-0 fd 3 for this single pin, asserted above as the argv token
    // and script shape). The concurrent fd-leak stress in spawn-sandbox
    // covers the parent-side invariant.

    // Append the workload after the native argv's trailing `--` via the
    // PreparedLaunch builder. `output()` configures stdin null and piped
    // stdout/stderr itself. All probe binaries are absolute because
    // PreparedLaunch clears the launcher env.
    let dst = secret_canonical.display().to_string();
    let workload = format!(
        "echo R5_HOST_PIN_NONCE={nonce}; \
         /usr/bin/stat -c 'mode=%a size=%s type=%F' '{dst}'; \
         echo BYTES:; /bin/cat '{dst}' | /usr/bin/wc -c; \
         if echo write-probe > '{dst}' 2>/dev/null; then echo WRITE=OK_BAD; else echo WRITE=DENIED; fi"
    );
    prepared.arg("/bin/sh").arg("-c").arg(workload);
    let output = prepared
        .output()
        .expect("spawn the host PreparedLaunch real bwrap workload");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    eprintln!("R5_HOST_P1_1_STDOUT_BEGIN\n{stdout}R5_HOST_P1_1_STDOUT_END");
    eprintln!("R5_HOST_P1_1_STDERR_BEGIN\n{stderr}R5_HOST_P1_1_STDERR_END");
    assert!(
        output.status.success(),
        "host FD-pinned bwrap workload must succeed; status={} stderr={stderr}",
        output.status
    );
    assert!(
        stdout.contains(&format!("R5_HOST_PIN_NONCE={nonce}")),
        "the workload ran inside the host-pinned sandbox: {stdout}"
    );
    assert!(
        stdout.contains("mode=444"),
        "host-pinned mask mode must be 444: {stdout}"
    );
    assert!(
        stdout.contains("size=0"),
        "host-pinned mask size must be 0: {stdout}"
    );
    assert!(
        stdout.contains("regular empty file"),
        "host-pinned mask type must be regular empty file: {stdout}"
    );
    assert!(
        stdout.contains("BYTES:\n0"),
        "host-pinned mask must report 0 bytes: {stdout}"
    );
    assert!(
        stdout.contains("WRITE=DENIED"),
        "the host-pinned mask must be read-only inside the sandbox: {stdout}"
    );
    assert!(
        !stdout.contains("R5-HOST-SECRET-REPLACEMENT"),
        "the replaced host marker must NOT reach the sandboxed mask: {stdout}"
    );
    eprintln!(
        "R5_HOST_P1_1_REAL_BWRAP_PIN_PROOF_OK nonce={nonce} fd={}",
        fd_token.to_string_lossy()
    );
}

// ---------------------------------------------------------------------------
// Codex R6 P2-6: when `canonical_workspace` is None the exit-file path must
// still reach the bwrap argv VERBATIM as `--setenv SPAWN_EXIT_FILE <host
// path>` (the old code emitted it only inside the canonical-workspace branch
// and `prepare_launch`'s env_clear then left the engine without an exit
// marker). The real-exec test proves the variable reaches the workload and
// the host observes the written marker file.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn r6_p2_6_exit_file_verbatim_when_canonical_none() {
    // Codex R6 P2-6 (word/argv contract through the public prepare path):
    // with no canonical-workspace projection, the launch exit_file is emitted
    // as an exact verbatim `--setenv SPAWN_EXIT_FILE <path>` window in the
    // PreparedLaunch command args, and none of the canonical-workspace env
    // words (SPAWN_WORKSPACE / SPAWN_SANDBOX_CANONICAL_WORKSPACE) appear.
    use spawn_core::port::ViewedLaunch;

    let Some(bwrap) = r5_host_resolve_bwrap() else {
        eprintln!("R6_P2_6_VERBATIM_SKIP: no executable bwrap found");
        return;
    };
    let scratch = crate::Scratch::new("spawn-view-r6-p2-6-exit-verbatim");
    let (mut view, workspace, codex_home) = codex_fixture(&scratch, None, None);
    view.program = bwrap.clone();

    let exit_file = workspace.join(format!(
        "r6-p2-6-exit-verbatim-{}.marker",
        r5_host_nonce("efv")
    ));
    let exit_str = exit_file.display().to_string();
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: None,
        exit_file: Some(&exit_str),
    };

    let prepared = view
        .prepare_launch(&launch)
        .expect("prepare_launch with canonical_workspace=None and an exit file");
    let args: Vec<OsString> = prepared.command().get_args().map(OsStr::to_owned).collect();

    let window = args
        .windows(3)
        .find(|w| {
            w[0] == OsStr::new("--setenv")
                && w[1] == OsStr::new("SPAWN_EXIT_FILE")
                && w[2] == exit_file.as_os_str()
        })
        .expect(
            "prepared argv must carry the verbatim [--setenv, SPAWN_EXIT_FILE, <exit_file>] window",
        );
    assert_eq!(
        window[2],
        exit_file.as_os_str(),
        "the exit path is used verbatim"
    );

    assert!(
        !args
            .windows(2)
            .any(|w| w[0] == OsStr::new("--setenv") && w[1] == OsStr::new("SPAWN_WORKSPACE")),
        "canonical_workspace=None must not emit SPAWN_WORKSPACE: {args:?}"
    );
    assert!(
        !args
            .iter()
            .any(|a| a == OsStr::new("SPAWN_SANDBOX_CANONICAL_WORKSPACE")),
        "canonical_workspace=None must not emit the canonical workspace marker: {args:?}"
    );
    assert!(
        !args
            .windows(2)
            .any(|w| w[0] == OsStr::new("--setenv") && w[1] == OsStr::new("PWD")),
        "the canonical branch also owns the PWD setenv; None must not emit it: {args:?}"
    );
    eprintln!(
        "R6_P2_6_EXIT_VERBATIM_OK exit_file={} bwrap={}",
        exit_file.display(),
        bwrap.display()
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)] // real host BwrapView launch: env word -> workload write -> host file proof
fn r6_p2_6_exit_file_reaches_workload_real_exec() {
    // Codex R6 P2-6 end-to-end: through the REAL host `BwrapView::
    // prepare_launch` -> real bwrap chain with a cleared launcher environment,
    // the verbatim `SPAWN_EXIT_FILE` --setenv reaches the workload; the
    // workload writes its marker there and the HOST sees the exact content at
    // the verbatim workspace path after the sandbox exits.
    use spawn_core::port::ViewedLaunch;

    let Some(bwrap) = r5_host_resolve_bwrap() else {
        eprintln!("R6_P2_6_REAL_SKIP: no executable bwrap found");
        return;
    };
    eprintln!("R6_P2_6_REAL_BWRAP={}", bwrap.display());

    let scratch = crate::Scratch::new("spawn-view-r6-p2-6-exit-real");
    let (mut view, workspace, codex_home) = codex_fixture(&scratch, None, None);
    view.program = bwrap.clone();

    let nonce = r5_host_nonce("efreal");
    let exit_file = workspace.join(format!("r6-p2-6-exit-{nonce}.txt"));
    let exit_str = exit_file.display().to_string();
    let expected_content = format!("R6-P2-6-EXIT-CONTENT-{nonce}\n");
    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: Some("w-r6-p2-6-exit"),
        exit_file: Some(&exit_str),
    };

    let mut prepared = view
        .prepare_launch(&launch)
        .expect("BwrapView::prepare_launch builds the exit-file launch");

    // The native argv already ends with the bwrap `--` separator; append the
    // workload as the bwrap command via the PreparedLaunch builder. All
    // helper paths are absolute because the PreparedLaunch command runs with
    // env_clear (every variable is an argv --setenv word). `output()`
    // configures stdin null and piped stdout/stderr and runs the R9 F6
    // CLOEXEC-serialized spawn window.
    let workload = format!(
        "echo R6_P2_6_EXIT_NONCE={nonce}; \
         printf '{expected_content}' > \"$SPAWN_EXIT_FILE\"; \
         echo EXIT_WRITE_RC=$?; \
         echo EXIT_FILE_CAT_BEGIN; /bin/cat \"$SPAWN_EXIT_FILE\"; echo EXIT_FILE_CAT_END"
    );
    prepared.arg("/bin/sh").arg("-c").arg(workload);
    let output = prepared
        .output()
        .expect("spawn the host exit-file real bwrap workload");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    eprintln!("R6_P2_6_EXIT_STDOUT_BEGIN\n{stdout}R6_P2_6_EXIT_STDOUT_END");
    eprintln!("R6_P2_6_EXIT_STDERR_BEGIN\n{stderr}R6_P2_6_EXIT_STDERR_END");

    assert!(
        output.status.success(),
        "exit-file workload must succeed; status={} stderr={stderr}",
        output.status
    );
    assert!(
        stdout.contains(&format!("R6_P2_6_EXIT_NONCE={nonce}")),
        "the workload ran inside the host view sandbox: {stdout}"
    );
    assert!(
        stdout.contains("EXIT_WRITE_RC=0"),
        "the workload must successfully write $SPAWN_EXIT_FILE: {stdout}"
    );
    assert!(
        stdout.contains(expected_content.trim_end()),
        "the workload must read back the marker it wrote: {stdout}"
    );

    // The host-visible exit file at the VERBATIM path carries exactly the
    // workload's content (the workspace is bound writable at its own path
    // when canonical_workspace is None).
    let host_content = std::fs::read_to_string(&exit_file).unwrap_or_else(|error| {
        panic!("host exit file {} must exist: {error}", exit_file.display())
    });
    assert_eq!(
        host_content, expected_content,
        "the host must observe the exact exit marker written through the sandbox"
    );
    eprintln!(
        "R6_P2_6_EXIT_FILE_REAL_EXEC_PROOF_OK nonce={nonce} exit={}",
        exit_file.display()
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)] // full native-plan -> projected prepare -> FD token index-shift proof
fn r6_p1_1_host_pin_argv_index_shifts_off_program_word() {
    // Codex R6 P1-1 host half (updated Codex R11 F1): `emit_mask_words`
    // records each MaskFile pin's argv_index against the FULL native argv
    // whose word 0 is the bwrap program. `execution_plan_from_native`
    // removes that program word and subtracts one from every pin index so
    // the unified `ExecutionPlan::prepare_launch` splices the exact slot in
    // the projected argv. This test locks the shift arithmetic and the
    // R11 ordinal-0 fd-3 token alignment through the public
    // `BwrapView::prepare_launch` path (no spawn needed). Coordinate
    // inspection uses `PreparedLaunch::target_args`; the trampoline
    // `command().get_args()` carries the extra interpreter/script/esc/k/prog
    // prefix and is NOT in plan-argv coordinates.
    use spawn_core::port::ViewedLaunch;
    use spawn_sandbox::PinnedMountKind;

    let Some(bwrap) = r5_host_resolve_bwrap() else {
        eprintln!("R6_P1_1_HOST_SHIFT_SKIP: no executable bwrap found");
        return;
    };
    let scratch = crate::Scratch::new("spawn-view-r6-p1-1-host-shift");
    let secret = scratch.join("home").join("r6-p1-1-host-shift-secret");
    let (mut view, workspace, codex_home) = codex_fixture(&scratch, None, Some(&secret));
    view.program = bwrap.clone();
    let secret_canonical = std::fs::canonicalize(&secret).expect("the secret fixture exists");

    let launch = ViewedLaunch {
        engine: "codex",
        workspace: &workspace.display().to_string(),
        engine_home: &codex_home.display().to_string(),
        worker_id: Some("w-r6-p1-1-shift"),
        exit_file: None,
    };

    // Native plan contract: word 0 is the program; the pin index names the
    // `--ro-bind <shared-empty> <canonical-secret>` triple in that full vector.
    let native = view
        .plan_native(&launch)
        .expect("native plan with the secret MaskFile pin");
    assert_eq!(native.argv[0], view.program.as_os_str());
    let pin = native
        .pinned_mounts
        .iter()
        .find(|p| p.kind == PinnedMountKind::MaskFile && p.dst == secret_canonical)
        .expect("one MaskFile pin at the canonical secret destination");
    let native_index = pin
        .argv_index
        .expect("host-emitted pins carry an argv_index against the native argv");
    assert_eq!(
        native.argv[native_index],
        OsStr::new("--ro-bind"),
        "the recorded native index must point at the MaskFile --ro-bind token"
    );
    assert_eq!(native.argv[native_index + 1], pin.src.as_os_str());
    assert_eq!(native.argv[native_index + 2], pin.dst.as_os_str());
    let pair_position = native
        .argv
        .windows(3)
        .position(|w| {
            w[0] == OsStr::new("--ro-bind")
                && w[1] == pin.src.as_os_str()
                && w[2] == pin.dst.as_os_str()
        })
        .expect("the native mask triple is present");
    assert_eq!(pair_position, native_index);

    // Public prepare path: projected argv drops the program word, the index
    // shifts down by one, and the indexed splice installs the R11 per-ordinal
    // fd window. Coordinates are read from target_args (plan-argv space).
    let prepared = view
        .prepare_launch(&launch)
        .expect("prepare_launch splices the shifted host pin slot");
    assert_eq!(prepared.pinned_mask_count(), 1);
    let (trampoline_kind, _trampoline_script) = r11_host_assert_trampoline_shape(&prepared);
    let args: Vec<OsString> = prepared.target_args().to_vec();
    let window_start = args
        .windows(5)
        .position(|w| {
            w[0] == OsStr::new("--perms")
                && w[1] == OsStr::new("0444")
                && w[2] == OsStr::new("--ro-bind-data")
                && w[4] == secret_canonical.as_os_str()
        })
        .expect("the spliced host --perms 0444 --ro-bind-data 3 <dst> window");
    assert_eq!(
        window_start,
        native_index - 1,
        "removing the native program word shifts the pin slot by exactly one"
    );
    let window = &args[window_start..window_start + 5];
    let fd_token = window[3].clone();
    assert_eq!(
        fd_token,
        OsStr::new("3"),
        "R11 F1: the shifted ordinal-0 host slot must use deterministic fd token 3"
    );
    assert!(
        !args.windows(3).any(|w| {
            w[0] == OsStr::new("--ro-bind")
                && w[1] == pin.src.as_os_str()
                && w[2] == pin.dst.as_os_str()
        }),
        "the indexed MaskFile path triple must have been replaced by the FD window"
    );
    eprintln!(
        "R6_P1_1_HOST_PIN_INDEX_SHIFT_OK native_index={native_index} projected_start={window_start} fd={} trampoline={trampoline_kind}",
        fd_token.to_string_lossy()
    );
}
