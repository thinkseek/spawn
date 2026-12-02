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

use spawn_gate::{ProcessExecutor, RunTree, ScenarioExecutor};
use spawn_sandbox::{BwrapBackend, SandboxBackend, SandboxError, SandboxProfile};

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
fn process_executor_runs_probe_through_bwrap() {
    let tmp = TempDir::new("live");
    let tree = tmp.path().join("tree");
    let home = tmp.path().join("home");
    fs::create_dir_all(&tree).expect("tree dir");
    fs::create_dir_all(&home).expect("home dir");
    write_file(
        &tree,
        "probe.sh",
        b"#!/bin/sh\n\
          echo spawn-gate-sandbox-marker-7f3a9c\n\
          exit 0\n",
    );

    let backend = BwrapBackend {
        bwrap_program: absolute_bwrap(),
        ..BwrapBackend::default()
    };
    let mut executor = ProcessExecutor {
        base_dir: tree.clone(),
        candidate_dir: tree.clone(),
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
        "probe must exit 0; stderr: {}",
        outcome.stderr
    );
    assert!(
        outcome.stdout.contains("spawn-gate-sandbox-marker-7f3a9c"),
        "marker missing from stdout: {}",
        outcome.stdout
    );
    eprintln!(
        "SANDBOX_WIRING_LIVE_OK exit={} stdout_marker=present duration_ms={}",
        outcome.exit_code, outcome.duration_ms
    );
}
