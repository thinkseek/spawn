#![cfg(test)]

use super::{
    AgyBrain, AgyDataDir, AgyWorkerHome, BwrapView, EnginePaths, EngineViews, ViewConfig,
    ViewEngine, lookup,
};
use std::ffi::OsStr;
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
/// the host-local wire emitter argv even though the two planners place
/// non-mount flags differently.
///
/// Generic over the word storage: the native planner uses `Vec<String>` while
/// the native `Vec<OsString>` is `Vec<OsString>` (R2 P1-3). All fixture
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
    // R3 umask matrix: pin the scratch root to an explicit private mode.
    // `Scratch::new` inherits the process umask (0775 under the integrator
    // service UMask=0002), and this root is a Higher ancestor of the mask
    // source chain; the merged strict ancestor rule correctly refuses a
    // non-sticky group-writable Higher ancestor. Explicit 0700 makes the
    // fixture identical at umask 0002/0022/0077.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700))
            .expect("pin codex fixture scratch root to 0700");
    }
    let home = scratch.join("home");
    let workspace = scratch.join("ws");
    let codex_home = home.join(".codex");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&codex_home).expect("codex home");
    let runtime = scratch.join("run");
    std::fs::create_dir_all(&runtime).expect("runtime");
    // The simulated XDG_RUNTIME_DIR stands in for `/run/user/<uid>`, which
    // systemd creates mode 0700; pin it so the chain is umask-independent
    // (under UMask=0002 create_dir_all would leave it 0775).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("pin the simulated XDG_RUNTIME_DIR to 0700");
    }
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

#[test]
fn p1_5_missing_canonical_workspace_mount_stream_round_trips_exactly_in_order() {
    use super::super::sandbox_wire::{WireMount, emit_mount_args_os, parse_bwrap_os_args};
    use spawn_core::port::ViewedLaunch;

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
    let native = view.plan_native(&launch).expect("native mirror plan");
    let native_stream = mount_stream(&native.argv);
    for flag in ["--ro-bind-try", "--dir", "--remount-ro"] {
        assert!(
            native_stream.iter().any(|word| word == flag),
            "native mirror stream must contain {flag}: {native_stream:?}"
        );
    }
    // The fixture is codex-only: it materializes only `~/.codex`, so the
    // native mount stream carries no sibling-engine driver or home refs.

    // Parse the native words and re-emit them through the host-local wire.
    // The parser must preserve RoBindTry/Dir/RemountRo as distinct variants.
    let (mounts, _vars, _unset, workdir) =
        parse_bwrap_os_args(&native.argv, &native.masks, &workspace)
            .expect("wire parsing preserves every mount variant");
    assert_eq!(workdir.as_deref(), Some(missing_canonical_root.as_path()));
    assert!(
        mounts
            .iter()
            .any(|m| matches!(m, WireMount::RoBindTry { .. })),
        "RoBindTry must survive parsing as its own variant"
    );
    assert!(
        mounts.iter().any(|m| matches!(m, WireMount::Dir { .. })),
        "--dir must survive parsing as WireMount::Dir"
    );
    assert!(
        mounts
            .iter()
            .any(|m| matches!(m, WireMount::RemountRo { .. })),
        "--remount-ro must survive parsing as WireMount::RemountRo"
    );

    let mut replay = vec![native.argv[0].clone()];
    emit_mount_args_os(&mounts, &mut replay).expect("re-emit parsed mirror mounts");
    let replay_stream = mount_stream(&replay);
    assert_eq!(
        native_stream, replay_stream,
        "the re-emitted mount stream must equal the native BwrapView stream          word-for-word and in order"
    );
}

#[test]
fn p1_3_engine_view_mask_file_round_trips_through_strict_real_file_validation() {
    use super::super::sandbox_wire::{WireMount, emit_mount_args_os, parse_bwrap_os_args};
    use spawn_core::port::ViewedLaunch;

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

    let native = view.plan_native(&launch).expect("native mask plan");
    // The view materializes its private 0444 empty regular file and binds it
    // over the secret `.pgpass`.
    let empty = view.empty_file().expect("view empty mask file");
    assert!(empty.is_file());
    let empty_word = empty.display().to_string();
    let native_stream = mount_stream(&native.argv);
    assert!(
        native_stream
            .windows(3)
            .any(|w| { w[0] == "--ro-bind" && w[1] == empty_word && w[2].ends_with(".pgpass") }),
        "native words must bind the real empty file over .pgpass: {native_stream:?}"
    );

    let (mounts, _vars, _unset, _workdir) =
        parse_bwrap_os_args(&native.argv, &native.masks, &workspace).expect("mask wire conversion");
    assert!(
        mounts
            .iter()
            .any(|m| matches!(m, WireMount::MaskFile { .. })),
        "the mask --ro-bind must classify as WireMount::MaskFile"
    );

    // The host-local wire's strict MaskFile validation stats the real 0444
    // file and accepts it (no /dev/null/symlink/FIFO shortcut).
    let mut replay = vec![native.argv[0].clone()];
    emit_mount_args_os(&mounts, &mut replay).expect("re-emit validates the real 0444 mask file");
    let stream = mount_stream(&replay);
    assert!(
        stream
            .windows(3)
            .any(|w| { w[0] == "--ro-bind" && w[1] == empty_word && w[2].ends_with(".pgpass") }),
        "re-emitted stream must carry the same mask triple: {stream:?}"
    );
}

#[cfg(unix)]
#[test]
fn r3_p1_5_native_plan_preserves_non_utf8_program_and_strict_plan_rejects_it() {
    use spawn_core::port::{EngineView, ViewedLaunch};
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

    // The wire parser works on native OsStrings without a lossy projection.
    let (mounts, _vars, _unset, _workdir) =
        super::super::sandbox_wire::parse_bwrap_os_args(&native.argv, &native.masks, &workspace)
            .expect("wire parses raw argv");
    assert!(!mounts.is_empty());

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
    use super::super::sandbox_wire::WireMount;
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
        super::super::sandbox_wire::parse_bwrap_os_args(&words, &[], Path::new("/unused-workdir"))
            .expect("parse the native mirror words");
    let parsed_target = mounts
        .iter()
        .find_map(|m| match m {
            WireMount::Symlink { target, link } if link == &raw_link => Some(target.clone()),
            _ => None,
        })
        .expect("the raw symlink is emitted and parsed as WireMount::Symlink");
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
    use super::super::sandbox_wire::PinnedMountKind;
    use spawn_core::port::ViewedLaunch;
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
    // Codex R4 P2-3: --setenv VALUES stay raw OsString bytes in the host
    // parser's environment map; only keys are strict UTF-8.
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
        super::super::sandbox_wire::parse_bwrap_os_args(&words, &[], Path::new("/unused-workdir"))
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
    let err = super::super::sandbox_wire::parse_bwrap_os_args(&bad_key, &[], Path::new("/unused"))
        .expect_err("non-UTF-8 setenv key must be rejected");
    assert!(err.contains("non-UTF-8"), "{err}");

    // A non-UTF-8 --unsetenv key is rejected at the same boundary.
    let bad_unset = vec![
        OsString::from("bwrap"),
        OsString::from("--unsetenv"),
        OsString::from_vec(b"UNSET-\xff".to_vec()),
    ];
    let err =
        super::super::sandbox_wire::parse_bwrap_os_args(&bad_unset, &[], Path::new("/unused"))
            .expect_err("non-UTF-8 unsetenv key must be rejected");
    assert!(err.contains("non-UTF-8"), "{err}");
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
    use super::super::sandbox_wire::PinnedMountKind;
    use spawn_core::port::ViewedLaunch;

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
