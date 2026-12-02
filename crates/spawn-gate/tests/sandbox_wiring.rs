//! Wiring tests for the `ProcessExecutor` → `SandboxProfile::gate_scenario`
//! → `BwrapBackend::plan` → `ExecutionPlan::prepare_launch` →
//! `PreparedLaunch::output` path (`#386`).
//!
//! The plan-shape test runs everywhere planning is possible. On shared hosts
//! whose FHS trees contain root-owned directories that are searchable but not
//! readable (the N252 build host has `/usr/local/tao/agent` mode `0711`),
//! spawn-sandbox's fail-closed socket audit refuses to plan until those paths
//! are hidden by an empty overlay; the team's cargo target-runner shim
//! (`tmp/r4-test-runner.sh` recipe) provides exactly that namespace. In a
//! plain run on such a polluted host the test emits a loud `SANDBOX_WIRING_
//! PLAN_SKIP` marker and returns; under the hide runner (or on a clean host)
//! every assertion below executes and `SANDBOX_WIRING_PLAN_SHAPE_OK` prints.
//! The real bwrap execution test is `#[ignore]` and is exercised manually
//! with `cargo test -p spawn-gate --test sandbox_wiring -- --ignored`.

#![allow(missing_docs)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_gate::{
    ProcessExecutor, RunTree, SCENARIO_START_MARKER, ScenarioExecutor, build_scenario_profile,
    stderr_has_start_marker, validate_scenario_basename,
};
use spawn_sandbox::{BwrapBackend, MountSpec, SandboxBackend, SandboxError, SandboxProfile};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spawn-gate-sandbox-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_file(root: &Path, rel: &str, content: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&full, content).expect("write file");
}

/// True only for the host-pollution class where the FHS socket walk cannot
/// read a restrictive monitoring-agent directory. Any other planning error
/// (profile shape, argv construction, pin validation) must still fail the
/// test.
fn is_unreadable_fhs_audit_block(detail: &str) -> bool {
    detail.contains("while auditing a mounted tree for Unix sockets")
        && detail.contains("permission denied")
}

/// Resolve an absolute `bwrap` executable for the real-launch probe.
///
/// `PreparedLaunch::output` spawns the plan program through a Command with a
/// cleared environment carrying only the gate profile vars (HOME/TMPDIR/
/// LC_ALL), so a bare relative `bwrap` word cannot be PATH-resolved at spawn
/// (ENOENT). Production callers inject a [`BwrapBackend`] whose
/// `bwrap_program` is absolute; this manual `--ignored` probe mirrors that by
/// checking the standard install locations (the workspace
/// `clippy::disallowed_methods` policy keeps `std::env::var*` out of all
/// targets, so the probe does not read `PATH` itself).
fn absolute_bwrap() -> PathBuf {
    for candidate in [
        // N252 shared build host: Codex-vendored bubblewrap on the user PATH.
        "/home/tiger/.local/bin/bwrap",
        "/usr/local/bin/bwrap",
        "/usr/bin/bwrap",
        "/bin/bwrap",
    ] {
        let path = Path::new(candidate);
        if path.is_file() {
            return path.to_path_buf();
        }
    }
    panic!("no absolute bwrap executable found in the standard locations")
}

#[test]
fn gate_scenario_plan_carries_chdir_and_command_tail() {
    let tmp = TempDir::new("plan");
    let tree = tmp.path().join("tree");
    let home = tmp.path().join("home");
    fs::create_dir_all(&tree).expect("tree dir");
    fs::create_dir_all(&home).expect("home dir");

    let profile = SandboxProfile::gate_scenario(
        &tree,
        &home,
        &[],
        None,
        None,
        vec!["sh".to_string(), "probe.sh".to_string()],
    )
    .expect("gate_scenario profile validates");

    let backend = BwrapBackend::default();
    let plan = match backend.plan(&profile) {
        Ok(plan) => plan,
        Err(SandboxError::BackendValidation(detail)) if is_unreadable_fhs_audit_block(&detail) => {
            eprintln!(
                "SANDBOX_WIRING_PLAN_SKIP: host FHS socket audit blocked by an \
                 unreadable mounted tree (use the r4 hide-overlay cargo runner \
                 to execute these assertions): {detail}"
            );
            return;
        }
        Err(err) => panic!("bwrap plan: {err}"),
    };

    assert!(
        plan.program.to_string_lossy().contains("bwrap"),
        "launcher should be bwrap: {}",
        plan.program.display()
    );
    assert_eq!(plan.workdir.as_deref(), Some(tree.as_path()));

    let chdir_pos = plan
        .argv
        .iter()
        .position(|arg| arg == std::ffi::OsStr::new("--chdir"))
        .expect("argv carries --chdir");
    assert_eq!(
        plan.argv[chdir_pos + 1],
        tree.as_os_str(),
        "--chdir target must be the tree (no Command::current_dir drift)"
    );

    // The bwrap command separator is the last `--`; the profile command
    // follows verbatim as `sh probe.sh`.
    let dash_pos = plan
        .argv
        .iter()
        .rposition(|arg| arg == std::ffi::OsStr::new("--"))
        .expect("argv carries the `--` separator");
    let tail: Vec<String> = plan.argv[dash_pos + 1..]
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(tail, vec!["sh".to_string(), "probe.sh".to_string()]);

    // Preparing the launch must succeed (pin-free gate scenario has no
    // mask trampoline; this builds the std::process::Command).
    let prepared = plan.prepare_launch().expect("prepare_launch");
    drop(prepared);

    eprintln!(
        "SANDBOX_WIRING_PLAN_SHAPE_OK program={} chdir={} tail=[sh, probe.sh]",
        plan.program.display(),
        tree.display()
    );
}

#[test]
#[ignore = "runs a real nested bwrap; run with -- --ignored"]
fn process_executor_runs_controller_scenario_through_bwrap() {
    let tmp = TempDir::new("live");
    let tree = tmp.path().join("tree");
    let home = tmp.path().join("home");
    let scenarios = tmp.path().join("scenarios");
    fs::create_dir_all(&tree).expect("tree dir");
    fs::create_dir_all(&home).expect("home dir");
    fs::create_dir_all(&scenarios).expect("scenarios dir");

    // The controller-owned scenario lives in the read-only scenarios dir and
    // prints its own stdout marker plus exits 0.
    write_file(
        &scenarios,
        "probe.sh",
        b"#!/bin/sh\n\
          echo spawn-gate-scenario-stdout-marker-7f3a9c\n\
          exit 0\n",
    );
    // A spoof scenario inside the candidate tree must never be executed: the
    // launcher invokes the absolute controller path. If the wrapper regressed
    // to a relative `sh probe.sh` with --chdir=tree, this spoof runs and the
    // assertion below sees exit 99 / SPOOF.
    write_file(
        &tree,
        "probe.sh",
        b"#!/bin/sh\n\
          echo SPOOF-CANDIDATE-TREE-SCENARIO\n\
          exit 99\n",
    );

    let backend = BwrapBackend {
        bwrap_program: absolute_bwrap(),
        ..BwrapBackend::default()
    };
    let mut executor = ProcessExecutor {
        base_dir: tree.clone(),
        candidate_dir: tree.clone(),
        scenarios_dir: scenarios.clone(),
        pg_socket: None,
        host_home: home,
        approved_toolchain_paths: Vec::new(),
        backend,
    };

    let outcome = executor
        .run(RunTree::Candidate, "probe.sh")
        .expect("scenario execution infrastructure works");
    assert_eq!(
        outcome.exit_code, 0,
        "controller probe must exit 0 (tree spoof must not run); stderr: {}",
        outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("spawn-gate-scenario-stdout-marker-7f3a9c"),
        "controller scenario stdout marker missing: {}",
        outcome.stdout
    );
    assert!(
        !outcome.stdout.contains("SPOOF-CANDIDATE-TREE-SCENARIO"),
        "candidate-tree spoof scenario was executed: {}",
        outcome.stdout
    );
    assert!(
        outcome.stderr.contains(SCENARIO_START_MARKER),
        "wrapper start marker must be on stderr: {}",
        outcome.stderr
    );
    eprintln!(
        "SANDBOX_WIRING_LIVE_OK exit={} stdout_marker=present start_marker=present duration_ms={}",
        outcome.exit_code, outcome.duration_ms
    );
}

#[test]
fn scenario_basename_validator_accepts_plain_names() {
    for name in ["001.sh", "check-tests.sh", "probe", "a-b_c.1.sh"] {
        validate_scenario_basename(name)
            .unwrap_or_else(|err| panic!("`{name}` must be accepted: {err}"));
    }
}

#[test]
fn scenario_basename_validator_rejects_unsafe_names() {
    for name in [
        "",
        "/etc/passwd",
        "../escape.sh",
        "a/b.sh",
        ".",
        "..",
        "a\0b.sh",
        "subdir/../probe.sh",
        "./probe.sh",
    ] {
        assert!(
            validate_scenario_basename(name).is_err(),
            "unsafe scenario name must be rejected: {name:?}"
        );
    }
}

#[test]
fn start_marker_detection_is_substring() {
    assert!(stderr_has_start_marker(&format!(
        "noise\n{SCENARIO_START_MARKER}\n"
    )));
    assert!(!stderr_has_start_marker("bwrap: Can't mount proc"));
    assert!(!stderr_has_start_marker(""));
}

#[test]
fn build_scenario_profile_stacks_ro_scenarios_and_marker_wrapper() {
    let tmp = TempDir::new("profile");
    let tree = tmp.path().join("tree");
    let home = tmp.path().join("home");
    let scenarios = tmp.path().join("scenarios");
    fs::create_dir_all(&tree).expect("tree dir");
    fs::create_dir_all(&home).expect("home dir");
    fs::create_dir_all(&scenarios).expect("scenarios dir");
    write_file(&scenarios, "probe.sh", b"#!/bin/sh\nexit 0\n");

    let profile = build_scenario_profile(&tree, &scenarios, &home, &[], None, "probe.sh")
        .expect("profile builds for a safe basename");

    // The scenarios RoBind is the LAST mount and binds src==dst at the
    // controller scenarios absolute path (stacked over the profile's tmpfs
    // layout when scenarios live under /tmp).
    match profile.mounts.last() {
        Some(MountSpec::RoBind { src, dst }) => {
            assert_eq!(src, &scenarios);
            assert_eq!(dst, &scenarios);
        }
        other => panic!("last mount must be RoBind(scenarios, scenarios), got {other:?}"),
    }

    // The command tail is the marker wrapper with the scenario path as $1.
    assert_eq!(profile.command[0], "sh");
    assert_eq!(profile.command[1], "-c");
    let wrapper = &profile.command[2];
    assert!(
        wrapper.contains(SCENARIO_START_MARKER),
        "wrapper must print the start marker: {wrapper}"
    );
    assert!(
        wrapper.contains("exec sh \"$1\""),
        "wrapper must exec the $1 scenario path: {wrapper}"
    );
    assert_eq!(profile.command[3], "spawn-gate-start");
    assert_eq!(
        profile.command[4],
        scenarios.join("probe.sh").to_string_lossy(),
        "scenario must be passed as an absolute path argv element"
    );
    assert_eq!(profile.command.len(), 5);
    assert_eq!(profile.workdir.as_deref(), Some(tree.as_path()));

    // Unsafe names fail at profile construction before any mount planning.
    assert!(build_scenario_profile(&tree, &scenarios, &home, &[], None, "../x.sh").is_err());
    assert!(build_scenario_profile(&tree, &scenarios, &home, &[], None, "a/b.sh").is_err());
}

#[test]
fn scenario_profile_plan_argv_carries_wrapper_tail() {
    let tmp = TempDir::new("argv");
    let tree = tmp.path().join("tree");
    let home = tmp.path().join("home");
    let scenarios = tmp.path().join("scenarios");
    fs::create_dir_all(&tree).expect("tree dir");
    fs::create_dir_all(&home).expect("home dir");
    fs::create_dir_all(&scenarios).expect("scenarios dir");
    write_file(&scenarios, "001.sh", b"exit 1\n");

    let profile = build_scenario_profile(&tree, &scenarios, &home, &[], None, "001.sh")
        .expect("profile builds");
    let backend = BwrapBackend::default();
    let plan = match backend.plan(&profile) {
        Ok(plan) => plan,
        Err(SandboxError::BackendValidation(detail)) if is_unreadable_fhs_audit_block(&detail) => {
            eprintln!("SANDBOX_WIRING_PLAN_SKIP: host FHS socket audit blocked: {detail}");
            return;
        }
        Err(err) => panic!("bwrap plan: {err}"),
    };

    let dash_pos = plan
        .argv
        .iter()
        .rposition(|arg| arg == std::ffi::OsStr::new("--"))
        .expect("argv carries the `--` separator");
    let tail: Vec<String> = plan.argv[dash_pos + 1..]
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        tail.len(),
        5,
        "wrapper command is exactly sh -c <w> <name> <path>"
    );
    assert_eq!(tail[0], "sh");
    assert_eq!(tail[1], "-c");
    assert!(tail[2].contains(SCENARIO_START_MARKER));
    assert_eq!(tail[3], "spawn-gate-start");
    assert_eq!(tail[4], scenarios.join("001.sh").to_string_lossy());
    assert_eq!(plan.workdir.as_deref(), Some(tree.as_path()));

    let prepared = plan.prepare_launch().expect("prepare_launch");
    drop(prepared);
    eprintln!("SANDBOX_WIRING_PROFILE_ARGV_OK tail_len=5");
}
