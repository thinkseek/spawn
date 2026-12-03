//! End-to-end tests for the Wave 4 Track 4B Dynamic Gate Runtime Kernel.
//!
//! Coverage (all through the real `spawn-gate pipeline-plan` /
//! `spawn-gate pipeline-run` binaries plus a small amount of library API):
//!
//! 1. Canonical IR v1 fixtures parse and strict validation rejects bad
//!    schema/bounds/unknown fields/traversal/cycles (also covered by the
//!    framework unit tests).
//! 2. Monotonic two-layer trust overlay: exact [`TrustViolation`] variants at
//!    library level and stable `[code]` exit-1 diagnostics at CLI level.
//! 3. Deterministic DAG behavior: glob skip/trigger (LF and NUL protocols),
//!    failed-upstream halt propagation, and neutral skip not blocking
//!    dependents.
//! 4. All five composable policy combinators with exact verdicts and exit
//!    codes: `pass_k_of_n`, `red_before_green`, `retry_on_flake`,
//!    `metric_guard` (absolute + baseline ratio + missing/ambiguous
//!    cannot-judge), and cross-stage `quorum` post-pass.
//! 5. Real temporary plugin directories: SHA-verified POSIX-sh and absolute
//!    shebang Python plugins executed through `pipeline-run`, immediate
//!    hot-swap reflection, library `reload_if_changed`, tampered SHA pin
//!    rejection, symlink-escape rejection, `..` traversal rejection at IR
//!    validation, missing execute bit, and HTTP-judge SSRF validation with
//!    local cannot-judge behavior.
//!
//! A final test runs a real `strict` bwrap stage when the host sandbox plan
//! succeeds and self-skips with a loud marker on the known N252 FHS-audit
//! block (same preflight convention as `run_spec_cli.rs`).

#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use spawn_gate::framework::plugin::{PluginRegistry, sha256_file, validate_http_judge_endpoint};
use spawn_gate::framework::{
    PlatformTrustFloor, SandboxLevel, TrustFloorIr, TrustViolation, merge_trust_overlay,
    parse_pipeline_ir,
};
use spawn_sandbox::{BwrapBackend, SandboxBackend, SandboxError, SandboxProfile};

static SEQ: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("spawn-w4-dyn-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn mkdir(&self, rel: &str) -> PathBuf {
        let p = self.path.join(rel);
        fs::create_dir_all(&p).expect("create dir");
        p
    }

    fn write_str(&self, rel: &str, content: &str) -> PathBuf {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&p, bytes).expect("write file");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct CliOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spawn-gate"))
}

fn run_bin(args: &[String]) -> CliOutput {
    let output = Command::new(bin_path())
        .args(args)
        .env_remove("SPAWN_GATE_VERDICT")
        .output()
        .expect("run spawn-gate binary");
    CliOutput {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run_pipeline(ir: &Path, extra: &[String]) -> CliOutput {
    let mut args = vec![
        "pipeline-run".to_string(),
        "--ir".to_string(),
        ir.display().to_string(),
    ];
    args.extend(extra.iter().cloned());
    run_bin(&args)
}

fn plan_pipeline(ir: &Path, extra: &[String]) -> CliOutput {
    let mut args = vec![
        "pipeline-plan".to_string(),
        "--ir".to_string(),
        ir.display().to_string(),
    ];
    args.extend(extra.iter().cloned());
    run_bin(&args)
}

/// Inline `--flag=value` argument for path-valued flags.
fn flag(name: &str, value: &Path) -> String {
    format!("{name}={}", value.display())
}

fn parse_json_output(out: &CliOutput) -> Value {
    serde_json::from_str(&out.stdout)
        .unwrap_or_else(|err| panic!("stdout must be JSON: {err}\nstdout={}", out.stdout))
}

fn stage_json<'a>(out: &'a Value, id: &str) -> &'a Value {
    out.get("stages")
        .and_then(Value::as_array)
        .and_then(|stages| {
            stages
                .iter()
                .find(|stage| stage.get("id").and_then(Value::as_str) == Some(id))
        })
        .unwrap_or_else(|| panic!("stage `{id}` not found in outcome: {out}"))
}

fn text<'a>(stage: &'a Value, key: &str) -> &'a str {
    stage.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn metric_value(out: &Value, name: &str) -> f64 {
    out.get("metrics")
        .and_then(Value::as_array)
        .and_then(|metrics| {
            metrics
                .iter()
                .find(|m| m.get("metric").and_then(Value::as_str) == Some(name))
        })
        .and_then(|m| m.get("value"))
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("metric `{name}` not found in outcome: {out}"))
}

fn set_executable(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 755");
}

// ---------------------------------------------------------------------------
// IR / floor fixture builders
// ---------------------------------------------------------------------------

fn floor_json(
    sandbox: &str,
    audit: bool,
    empty_tests: bool,
    timeout_s: u64,
    paths: &[&str],
) -> Value {
    json!({
        "protected_paths": paths,
        "min_sandbox": sandbox,
        "require_static_audit": audit,
        "forbid_empty_tests": empty_tests,
        "max_timeout_s": timeout_s,
    })
}

/// Permissive operator/project floor used by the reliable direct-execution
/// E2E tests on the polluted N252 host (the secure default platform floor is
/// strict and is exercised separately by the trust tests).
fn loose_floor() -> Value {
    floor_json("none", false, false, 3600, &[])
}

fn write_json_file(tmp: &TempDir, rel: &str, value: &Value) -> PathBuf {
    tmp.write_str(
        rel,
        &serde_json::to_string_pretty(value).expect("serialize fixture"),
    )
}

fn write_loose_platform(tmp: &TempDir) -> PathBuf {
    write_json_file(tmp, "platform-loose.json", &loose_floor())
}

fn write_ir(tmp: &TempDir, rel: &str, ir: &Value) -> PathBuf {
    write_json_file(tmp, rel, ir)
}

// Test fixture builders take owned JSON values so call sites can pass fresh
// `json!` documents directly; the values are embedded into the returned IR.
#[allow(clippy::needless_pass_by_value)]
fn base_ir(
    name: &str,
    floor: Value,
    plugins: Vec<Value>,
    stages: Vec<Value>,
    topo: &[&str],
) -> Value {
    json!({
        "schema_version": 1,
        "name": name,
        "version": 1,
        "trust_floor": floor,
        "plugins": plugins,
        "policies": {},
        "stages": stages,
        "topo_order": topo,
    })
}

#[allow(clippy::too_many_arguments)] // one parameter per canonical StageDef field
#[allow(clippy::needless_pass_by_value)] // owned action/policy JSON embedded in the fixture
fn stage(
    id: &str,
    kind: &str,
    depends_on: &[&str],
    when_changed: &[&str],
    sandbox: &str,
    timeout_s: u64,
    action: Value,
    policy: Vec<Value>,
) -> Value {
    json!({
        "id": id,
        "kind": kind,
        "depends_on": depends_on,
        "when_changed": when_changed,
        "sandbox": sandbox,
        "timeout_s": timeout_s,
        "concurrency": "serial",
        "cache_inputs": [],
        "env": {},
        "action": action,
        "policy": policy,
    })
}

fn command_action(argv: &[&str]) -> Value {
    json!({ "kind": "command", "argv": argv })
}

fn builtin_action(name: &str) -> Value {
    json!({ "kind": "builtin", "name": name })
}

fn plugin_action(plugin: &str, args: &[&str]) -> Value {
    json!({ "kind": "plugin", "plugin": plugin, "args": args })
}

fn guard(metric: &str, op: &str, value: f64) -> Value {
    json!({ "kind": "metric_guard", "metric": metric, "op": op, "value": value })
}

fn plugin_def(name: &str, kind: &str, entrypoint: &str, sha256: Option<&str>) -> Value {
    json!({
        "name": name,
        "kind": kind,
        "entrypoint": entrypoint,
        "capabilities": [],
        "sha256": sha256,
    })
}

fn plugin_stage(id: &str, plugin: &str, args: &[&str], policy: Vec<Value>) -> Value {
    stage(
        id,
        "benchmark",
        &[],
        &[],
        "none",
        30,
        plugin_action(plugin, args),
        policy,
    )
}

fn plugin_pipeline_ir(name: &str, plugins: &[Value], stages: &[Value], topo: &[&str]) -> Value {
    base_ir(name, loose_floor(), plugins.to_vec(), stages.to_vec(), topo)
}

// ---------------------------------------------------------------------------
// Group 1: CLI contract, help, usage errors, canonical fixture / strict parse
// ---------------------------------------------------------------------------

#[test]
fn cli_help_and_argument_errors() {
    let help_plan = run_bin(&["pipeline-plan".to_string(), "--help".to_string()]);
    assert_eq!(help_plan.code, 0);
    assert!(help_plan.stdout.contains("pipeline-plan --ir"));
    assert!(help_plan.stdout.contains("Exit codes: 0 passed"));

    let help_run = run_bin(&["pipeline-run".to_string(), "-h".to_string()]);
    assert_eq!(help_run.code, 0);
    assert!(help_run.stdout.contains("pipeline-run --ir"));

    let no_ir = run_bin(&["pipeline-plan".to_string()]);
    assert_eq!(no_ir.code, 2);
    assert!(no_ir.stderr.contains("missing required --ir"));

    let unknown = run_bin(&["pipeline-run".to_string(), "--bogus".to_string()]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("unknown pipeline flag"));

    let missing_value = run_bin(&["pipeline-plan".to_string(), "--ir".to_string()]);
    assert_eq!(missing_value.code, 2);
    assert!(missing_value.stderr.contains("requires a value"));

    let tmp = TempDir::new("cli-errors");

    let missing_file = run_pipeline(&tmp.path().join("nope.json"), &[]);
    assert_eq!(missing_file.code, 2);
    assert!(missing_file.stderr.contains("read IR file"));

    let bad_json = tmp.write_str("bad.json", "{ not json");
    let bad_out = run_pipeline(&bad_json, &[]);
    assert_eq!(bad_out.code, 2);
    assert!(bad_out.stderr.contains("invalid pipeline IR JSON"));

    let mut schema_ir = base_ir("bad-schema", loose_floor(), vec![], vec![], &[]);
    schema_ir["schema_version"] = json!(2);
    let schema_path = write_ir(&tmp, "schema2.json", &schema_ir);
    let schema_out = run_pipeline(&schema_path, &[]);
    assert_eq!(schema_out.code, 2);
    assert!(schema_out.stderr.contains("schema_version must be 1"));

    // Declaring plugins without --plugin-dir is a setup error (after the
    // trust overlay merges, so supply the permissive platform floor).
    let platform = write_loose_platform(&tmp);
    let needs_plugin = plugin_pipeline_ir(
        "needs-plugin",
        &[plugin_def("p", "executable", "p.sh", None)],
        &[plugin_stage("s", "p", &[], vec![])],
        &["s"],
    );
    let needs_path = write_ir(&tmp, "needs-plugin.json", &needs_plugin);
    let no_plugin_dir_out = run_pipeline(&needs_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(no_plugin_dir_out.code, 2);
    assert!(no_plugin_dir_out.stderr.contains("--plugin-dir"));
}

#[test]
fn plan_emits_contract_json_and_rejects_strict_documents() {
    let tmp = TempDir::new("plan-contract");
    let platform = write_loose_platform(&tmp);

    let ir = base_ir(
        "plan-canonical",
        loose_floor(),
        vec![plugin_def("sh-plugin", "executable", "run.sh", None)],
        vec![
            stage(
                "a",
                "build",
                &[],
                &["src/**"],
                "strict",
                600,
                command_action(&["sh", "-c", "true"]),
                vec![json!({"kind": "pass_k_of_n", "k": 3, "n": 3})],
            ),
            stage(
                "b",
                "judge",
                &["a"],
                &[],
                "none",
                30,
                plugin_action("sh-plugin", &["x"]),
                vec![guard("p99_ms", "le", 1.05)],
            ),
        ],
        &["a", "b"],
    );
    let ir_path = write_ir(&tmp, "canonical.json", &ir);

    let out = plan_pipeline(&ir_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let plan = parse_json_output(&out);
    assert_eq!(plan["kind"], "spawn_gate_pipeline_plan");
    assert_eq!(plan["schema_version"], 1);
    assert_eq!(plan["name"], "plan-canonical");
    assert_eq!(plan["version"], 1);
    assert_eq!(plan["topo_order"], json!(["a", "b"]));
    assert_eq!(plan["waves"], json!([["a"], ["b"]]));
    assert_eq!(plan["trust_floor"]["min_sandbox"], "none");
    assert_eq!(plan["plugins"][0]["name"], "sh-plugin");

    let plan_a = stage_json(&plan, "a");
    assert_eq!(plan_a["would_run"], false);
    assert_eq!(plan_a["matched_changed"], json!([]));
    assert_eq!(plan_a["policy_kinds"], json!(["pass_k_of_n"]));
    assert_eq!(plan_a["sandbox"], "strict");
    let plan_b = stage_json(&plan, "b");
    assert_eq!(plan_b["would_run"], true);
    assert_eq!(plan_b["policy_kinds"], json!(["metric_guard"]));

    // Supplying changed paths matching `src/**` flips would_run and records
    // the matched paths deterministically.
    let changed = tmp.write_str("changed-src.txt", "src/main.rs\n");
    let triggered = plan_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &changed),
        ],
    );
    assert_eq!(triggered.code, 0, "stderr={}", triggered.stderr);
    let triggered_plan = parse_json_output(&triggered);
    assert_eq!(stage_json(&triggered_plan, "a")["would_run"], true);
    assert_eq!(
        stage_json(&triggered_plan, "a")["matched_changed"],
        json!(["src/main.rs"])
    );

    // Unknown top-level field is denied.
    let mut unknown = ir.clone();
    unknown["bogus"] = json!(1);
    let unknown_path = write_ir(&tmp, "unknown.json", &unknown);
    let unknown_out = plan_pipeline(&unknown_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(unknown_out.code, 2);
    assert!(
        unknown_out.stderr.contains("invalid pipeline IR JSON")
            && unknown_out.stderr.contains("unknown field"),
        "stderr={}",
        unknown_out.stderr
    );

    // Traversal plugin entrypoint fails semantic validation.
    let mut traversal = ir.clone();
    traversal["plugins"][0]["entrypoint"] = json!("../run.sh");
    let traversal_path = write_ir(&tmp, "traversal.json", &traversal);
    let traversal_out = plan_pipeline(&traversal_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(traversal_out.code, 2);
    assert!(
        traversal_out.stderr.contains("unsafe path"),
        "stderr={}",
        traversal_out.stderr
    );

    // topo_order contradicting dependencies is rejected.
    let mut cycle = ir.clone();
    cycle["topo_order"] = json!(["b", "a"]);
    let cycle_path = write_ir(&tmp, "cycle.json", &cycle);
    let cycle_out = plan_pipeline(&cycle_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(cycle_out.code, 2);
    assert!(
        cycle_out.stderr.contains("invalid pipeline DAG"),
        "stderr={}",
        cycle_out.stderr
    );
}

// ---------------------------------------------------------------------------
// Group 2: monotonic two-layer trust overlay
// ---------------------------------------------------------------------------

#[test]
fn trust_monotonic_enforcement_exact_violations() {
    // Library level: the shipped secure platform floor is strict; a loose
    // project overlay is the exact SandboxWeakened variant.
    let platform = PlatformTrustFloor::secure_default();
    let loose_project: TrustFloorIr =
        serde_json::from_value(loose_floor()).expect("loose floor deserializes");
    let violation = merge_trust_overlay(&platform, &loose_project)
        .expect_err("loose project must weaken the strict platform floor");
    assert!(matches!(
        violation,
        TrustViolation::SandboxWeakened {
            platform: SandboxLevel::Strict,
            project: SandboxLevel::None,
        }
    ));
    assert_eq!(violation.code(), "sandbox_weakened");

    // A strengthening project merges: sandbox stays strict, timeout tightens
    // to the project ceiling, and platform paths survive the union.
    let strict_project: TrustFloorIr =
        serde_json::from_value(floor_json("strict", true, true, 600, &["proj/"]))
            .expect("strict floor deserializes");
    let merged = merge_trust_overlay(&platform, &strict_project).expect("strengthening merges");
    assert_eq!(merged.floor.min_sandbox, SandboxLevel::Strict);
    assert_eq!(merged.floor.max_timeout_s, 600);
    assert!(merged.floor.protected_paths.contains(&"proj/".to_string()));
    assert!(
        merged
            .floor
            .protected_paths
            .contains(&"Cargo.lock".to_string())
    );
    assert!(merged.floor.require_static_audit);
    assert!(merged.floor.forbid_empty_tests);

    let tmp = TempDir::new("trust-monotonic");

    // CLI (a): no platform file -> secure default strict vs loose project.
    let weak_ir = base_ir("trust-weak", loose_floor(), vec![], vec![], &[]);
    let weak_path = write_ir(&tmp, "weak.json", &weak_ir);
    let weak_out = plan_pipeline(&weak_path, &[]);
    assert_eq!(weak_out.code, 1);
    assert!(
        weak_out.stderr.contains("[sandbox_weakened]"),
        "stderr={}",
        weak_out.stderr
    );

    // CLI (b): platform requires static audit; project turns it off.
    let audit_platform = write_json_file(
        &tmp,
        "platform-audit.json",
        &floor_json("none", true, false, 3600, &[]),
    );
    let no_audit_ir = base_ir(
        "trust-audit",
        floor_json("none", false, false, 3600, &[]),
        vec![],
        vec![],
        &[],
    );
    let no_audit_path = write_ir(&tmp, "no-audit.json", &no_audit_ir);
    let audit_out = plan_pipeline(&no_audit_path, &[flag("--trust-floor", &audit_platform)]);
    assert_eq!(audit_out.code, 1);
    assert!(
        audit_out.stderr.contains("[static_audit_disabled]"),
        "stderr={}",
        audit_out.stderr
    );

    // CLI (c): project timeout ceiling above the platform ceiling.
    let timeout_platform = write_json_file(
        &tmp,
        "platform-timeout.json",
        &floor_json("none", false, false, 60, &[]),
    );
    let timeout_ir = base_ir(
        "trust-timeout",
        floor_json("none", false, false, 3600, &[]),
        vec![],
        vec![],
        &[],
    );
    let timeout_path = write_ir(&tmp, "timeout.json", &timeout_ir);
    let timeout_out = plan_pipeline(&timeout_path, &[flag("--trust-floor", &timeout_platform)]);
    assert_eq!(timeout_out.code, 1);
    assert!(
        timeout_out.stderr.contains("[timeout_ceiling_exceeded]"),
        "stderr={}",
        timeout_out.stderr
    );

    // CLI (d): an unsafe project protected path is rejected by strict IR
    // validation at parse time (rc2, `unsafe path`). The trust merge layer
    // independently defends in depth with TrustViolation::UnsafeProtectedPath.
    let loose_platform = write_loose_platform(&tmp);
    let bad_path_ir = base_ir(
        "trust-path",
        floor_json("none", false, false, 3600, &["../escape"]),
        vec![],
        vec![],
        &[],
    );
    let bad_path_doc = write_ir(&tmp, "bad-path.json", &bad_path_ir);
    let bad_path_out = plan_pipeline(&bad_path_doc, &[flag("--trust-floor", &loose_platform)]);
    assert_eq!(bad_path_out.code, 2);
    assert!(
        bad_path_out.stderr.contains("unsafe path"),
        "stderr={}",
        bad_path_out.stderr
    );
    let bad_floor: TrustFloorIr =
        serde_json::from_value(floor_json("none", false, false, 3600, &["../escape"]))
            .expect("bad floor shape still deserializes");
    let unsafe_violation = merge_trust_overlay(&PlatformTrustFloor::secure_default(), &bad_floor)
        .expect_err("trust merge must reject traversal protected paths");
    assert!(matches!(
        unsafe_violation,
        TrustViolation::UnsafeProtectedPath { .. }
    ));
    assert_eq!(unsafe_violation.code(), "unsafe_protected_path");

    // CLI (e): a stage weaker than the effective floor is rejected at plan.
    let strict_platform = write_json_file(
        &tmp,
        "platform-strict.json",
        &floor_json("strict", true, true, 3600, &[]),
    );
    let stage_weak_ir = base_ir(
        "stage-weak",
        floor_json("strict", true, true, 3600, &[]),
        vec![],
        vec![stage(
            "w",
            "build",
            &[],
            &[],
            "none",
            30,
            builtin_action("pass"),
            vec![],
        )],
        &["w"],
    );
    let stage_weak_path = write_ir(&tmp, "stage-weak.json", &stage_weak_ir);
    let stage_weak_out =
        plan_pipeline(&stage_weak_path, &[flag("--trust-floor", &strict_platform)]);
    assert_eq!(stage_weak_out.code, 1);
    assert!(
        stage_weak_out.stderr.contains("[stage_sandbox_too_weak]"),
        "stderr={}",
        stage_weak_out.stderr
    );
}

// ---------------------------------------------------------------------------
// Group 3: DAG glob scheduling and halt propagation
// ---------------------------------------------------------------------------

#[test]
fn dag_glob_skip_and_trigger() {
    let tmp = TempDir::new("dag-glob");
    let platform = write_loose_platform(&tmp);
    let ir = base_ir(
        "glob-pipeline",
        loose_floor(),
        vec![],
        vec![stage(
            "g",
            "build",
            &[],
            &["src/**"],
            "none",
            30,
            command_action(&["sh", "-c", "echo GLOB_RAN_MARKER"]),
            vec![],
        )],
        &["g"],
    );
    let ir_path = write_ir(&tmp, "glob.json", &ir);

    // No glob match -> neutral skip, pipeline still passes.
    let docs_changed = tmp.write_str("changed-docs.txt", "docs/readme.md\n");
    let skip_out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &docs_changed),
        ],
    );
    assert_eq!(skip_out.code, 0, "stderr={}", skip_out.stderr);
    let skip_plan = parse_json_output(&skip_out);
    assert_eq!(skip_plan["overall"], "passed");
    let skipped = stage_json(&skip_plan, "g");
    assert_eq!(skipped["status"], "skipped_unchanged");
    assert_eq!(skipped["stdout_preview"], "");
    assert_eq!(skip_plan["counts"]["skipped_unchanged"], 1);

    // A matching deep path triggers the stage and captures its output.
    let src_changed = tmp.write_str("changed-src.txt", "src/a/b/main.rs\n");
    let run_out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &src_changed),
        ],
    );
    assert_eq!(run_out.code, 0, "stderr={}", run_out.stderr);
    let run_plan = parse_json_output(&run_out);
    let ran = stage_json(&run_plan, "g");
    assert_eq!(ran["status"], "accepted");
    assert!(text(ran, "stdout_preview").contains("GLOB_RAN_MARKER"));
    assert_eq!(ran["matched_changed"], json!(["src/a/b/main.rs"]));
    assert_eq!(ran["attempts"][0]["exit_code"], 0);

    // NUL-delimited protocol with two paths: only the matching one is kept.
    let nul_changed = tmp.write_bytes("changed.nul", b"docs/x.md\0src/lib.rs\0");
    let nul_out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &nul_changed),
        ],
    );
    assert_eq!(nul_out.code, 0, "stderr={}", nul_out.stderr);
    let nul_plan = parse_json_output(&nul_out);
    assert_eq!(
        stage_json(&nul_plan, "g")["matched_changed"],
        json!(["src/lib.rs"])
    );
}

#[test]
fn dag_failed_upstream_halts_and_propagates() {
    let tmp = TempDir::new("dag-halt");
    let platform = write_loose_platform(&tmp);
    let ir = base_ir(
        "halt-pipeline",
        loose_floor(),
        vec![],
        vec![
            stage(
                "up",
                "build",
                &[],
                &[],
                "none",
                30,
                command_action(&["sh", "-c", "echo UP_OUT; echo UP_ERR_MARKER >&2; exit 1"]),
                vec![],
            ),
            stage(
                "down",
                "judge",
                &["up"],
                &[],
                "none",
                30,
                command_action(&["sh", "-c", "echo DOWN_RAN_MARKER"]),
                vec![],
            ),
        ],
        &["up", "down"],
    );
    let ir_path = write_ir(&tmp, "halt.json", &ir);

    let out = run_pipeline(&ir_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(out.code, 1, "stdout={}", out.stdout);
    let plan = parse_json_output(&out);
    assert_eq!(plan["overall"], "rejected");

    let up = stage_json(&plan, "up");
    assert_eq!(up["status"], "rejected");
    assert_eq!(up["exit_code"], 1);
    assert!(text(up, "stderr_preview").contains("UP_ERR_MARKER"));

    let down = stage_json(&plan, "down");
    assert_eq!(down["status"], "skipped_dependency");
    assert_eq!(
        down["attempts"].as_array().expect("attempts array").len(),
        0
    );
    assert!(
        down["reason"]
            .as_str()
            .unwrap_or("")
            .contains("upstream stage `up`"),
        "reason={}",
        down["reason"]
    );
    assert_eq!(plan["counts"]["rejected"], 1);
    assert_eq!(plan["counts"]["skipped_dependency"], 1);
}

#[test]
fn dag_skipped_unchanged_does_not_block_dependent() {
    let tmp = TempDir::new("dag-skip-neutral");
    let platform = write_loose_platform(&tmp);
    let ir = base_ir(
        "neutral-skip",
        loose_floor(),
        vec![],
        vec![
            stage(
                "up",
                "build",
                &[],
                &["never/**"],
                "none",
                30,
                builtin_action("pass"),
                vec![],
            ),
            stage(
                "down",
                "build",
                &["up"],
                &[],
                "none",
                30,
                command_action(&["sh", "-c", "echo DOWN_OK_MARKER"]),
                vec![],
            ),
        ],
        &["up", "down"],
    );
    let ir_path = write_ir(&tmp, "neutral.json", &ir);
    let changed = tmp.write_str("changed.txt", "docs/notes.md\n");

    let out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &changed),
        ],
    );
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let plan = parse_json_output(&out);
    assert_eq!(plan["overall"], "passed");
    assert_eq!(stage_json(&plan, "up")["status"], "skipped_unchanged");
    let down = stage_json(&plan, "down");
    assert_eq!(down["status"], "accepted");
    assert!(text(down, "stdout_preview").contains("DOWN_OK_MARKER"));
    assert_eq!(plan["counts"]["skipped_unchanged"], 1);
    assert_eq!(plan["counts"]["accepted"], 1);
}

// ---------------------------------------------------------------------------
// Group 4: the five composable policy combinators
// ---------------------------------------------------------------------------

const ATTEMPT_BRANCH_SCRIPT: &str = r#"if [ "$SPAWN_GATE_ATTEMPT" = "1" ]; then echo "attempt-one-red"; exit 1; fi; echo "attempt-$SPAWN_GATE_ATTEMPT-green""#;

#[test]
fn policy_pass_k_of_n_counts_attempts() {
    let tmp = TempDir::new("policy-passk");
    let platform = write_loose_platform(&tmp);

    // k=2 n=3 with the first attempt red and the next two green: accepted.
    let accept_ir = base_ir(
        "passk-accept",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", ATTEMPT_BRANCH_SCRIPT]),
            vec![json!({"kind": "pass_k_of_n", "k": 2, "n": 3})],
        )],
        &["s"],
    );
    let accept_path = write_ir(&tmp, "passk-accept.json", &accept_ir);
    let accept_out = run_pipeline(&accept_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(accept_out.code, 0, "stderr={}", accept_out.stderr);
    let accept_plan = parse_json_output(&accept_out);
    let s = stage_json(&accept_plan, "s");
    assert_eq!(s["status"], "accepted");
    let codes: Vec<i32> = s["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| i32::try_from(a["exit_code"].as_i64().unwrap()).unwrap())
        .collect();
    assert_eq!(codes, vec![1, 0, 0]);
    assert!(s["reason"].as_str().unwrap_or("").contains("passed 2/3"));

    // k=3 n=3 against the same script: only two successes -> rejected.
    let reject_ir = base_ir(
        "passk-reject",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", ATTEMPT_BRANCH_SCRIPT]),
            vec![json!({"kind": "pass_k_of_n", "k": 3, "n": 3})],
        )],
        &["s"],
    );
    let reject_path = write_ir(&tmp, "passk-reject.json", &reject_ir);
    let reject_out = run_pipeline(&reject_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(reject_out.code, 1);
    let reject_plan = parse_json_output(&reject_out);
    assert_eq!(stage_json(&reject_plan, "s")["status"], "rejected");
    assert_eq!(reject_plan["overall"], "rejected");
}

#[test]
fn policy_red_before_green_colors() {
    let tmp = TempDir::new("policy-rbg");
    let platform = write_loose_platform(&tmp);

    let red_then_green = r#"if [ "$SPAWN_GATE_ATTEMPT" = "1" ]; then echo red-first; exit 1; fi; echo green-second; exit 0"#;
    let ok_ir = base_ir(
        "rbg-ok",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", red_then_green]),
            vec![json!({"kind": "red_before_green"})],
        )],
        &["s"],
    );
    let ok_path = write_ir(&tmp, "rbg-ok.json", &ok_ir);
    let ok_out = run_pipeline(&ok_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(ok_out.code, 0, "stderr={}", ok_out.stderr);
    let ok_plan = parse_json_output(&ok_out);
    let s = stage_json(&ok_plan, "s");
    assert_eq!(s["status"], "accepted");
    assert_eq!(s["attempts"].as_array().unwrap().len(), 2);

    // First attempt already green -> main_red violation.
    let first_green = "echo green-on-attempt-one; exit 0";
    let main_red_ir = base_ir(
        "rbg-mainred",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", first_green]),
            vec![json!({"kind": "red_before_green"})],
        )],
        &["s"],
    );
    let main_red_path = write_ir(&tmp, "rbg-mainred.json", &main_red_ir);
    let main_red_out = run_pipeline(&main_red_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(main_red_out.code, 1);
    let main_red_plan = parse_json_output(&main_red_out);
    assert_eq!(stage_json(&main_red_plan, "s")["status"], "main_red");

    // Both attempts red -> plain rejection.
    let always_red = "echo always-red; exit 1";
    let red_ir = base_ir(
        "rbg-red",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", always_red]),
            vec![json!({"kind": "red_before_green"})],
        )],
        &["s"],
    );
    let red_path = write_ir(&tmp, "rbg-red.json", &red_ir);
    let red_out = run_pipeline(&red_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(red_out.code, 1);
    assert_eq!(
        stage_json(&parse_json_output(&red_out), "s")["status"],
        "rejected"
    );
}

#[test]
fn policy_retry_on_flake_recovers_or_exhausts() {
    let tmp = TempDir::new("policy-retry");
    let platform = write_loose_platform(&tmp);

    // Fails attempt 1, recovers on attempt 2 -> flaked but pipeline passes.
    let recover_script = r#"if [ "$SPAWN_GATE_ATTEMPT" = "1" ]; then echo flaky-red; exit 1; fi; echo recovered; exit 0"#;
    let recover_ir = base_ir(
        "retry-recover",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", recover_script]),
            vec![json!({"kind": "retry_on_flake", "max_retries": 2})],
        )],
        &["s"],
    );
    let recover_path = write_ir(&tmp, "retry-recover.json", &recover_ir);
    let recover_out = run_pipeline(&recover_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(recover_out.code, 0, "stderr={}", recover_out.stderr);
    let recover_plan = parse_json_output(&recover_out);
    let s = stage_json(&recover_plan, "s");
    assert_eq!(s["status"], "flaked");
    assert_eq!(s["attempts"].as_array().unwrap().len(), 2);
    assert!(
        s["reason"]
            .as_str()
            .unwrap_or("")
            .contains("recovered on attempt 2")
    );
    assert_eq!(recover_plan["overall"], "passed");
    assert_eq!(recover_plan["counts"]["flaked"], 1);

    // Every attempt fails within max_retries=1 (budget 2) -> rejected.
    let exhaust_ir = base_ir(
        "retry-exhaust",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", "echo boom; exit 1"]),
            vec![json!({"kind": "retry_on_flake", "max_retries": 1})],
        )],
        &["s"],
    );
    let exhaust_path = write_ir(&tmp, "retry-exhaust.json", &exhaust_ir);
    let exhaust_out = run_pipeline(&exhaust_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(exhaust_out.code, 1);
    let exhaust_plan = parse_json_output(&exhaust_out);
    let exhausted = stage_json(&exhaust_plan, "s");
    assert_eq!(exhausted["status"], "rejected");
    assert_eq!(exhausted["attempts"].as_array().unwrap().len(), 2);
    assert!(
        exhausted["reason"]
            .as_str()
            .unwrap_or("")
            .contains("all 2 attempts failed")
    );

    // First attempt green -> accepted with a single attempt (no retries).
    let first_ok_ir = base_ir(
        "retry-firstok",
        loose_floor(),
        vec![],
        vec![stage(
            "s",
            "build",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", "echo first-ok; exit 0"]),
            vec![json!({"kind": "retry_on_flake", "max_retries": 2})],
        )],
        &["s"],
    );
    let first_ok_path = write_ir(&tmp, "retry-firstok.json", &first_ok_ir);
    let first_ok_out = run_pipeline(&first_ok_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(first_ok_out.code, 0, "stderr={}", first_ok_out.stderr);
    let first_ok_plan = parse_json_output(&first_ok_out);
    let first = stage_json(&first_ok_plan, "s");
    assert_eq!(first["status"], "accepted");
    assert_eq!(first["attempts"].as_array().unwrap().len(), 1);
}

fn run_metric_case(
    tmp: &TempDir,
    label: &str,
    script: &str,
    policy: Value,
    baseline_content: Option<&str>,
) -> CliOutput {
    let platform = write_loose_platform(tmp);
    let ir = base_ir(
        &format!("metric-{label}"),
        loose_floor(),
        vec![],
        vec![stage(
            "m",
            "benchmark",
            &[],
            &[],
            "none",
            30,
            command_action(&["sh", "-c", script]),
            vec![policy],
        )],
        &["m"],
    );
    let ir_path = write_ir(tmp, &format!("metric-{label}.json"), &ir);
    let mut extra = vec![flag("--trust-floor", &platform)];
    if let Some(content) = baseline_content {
        let baseline = tmp.write_str(&format!("baseline-{label}"), content);
        extra.push(flag("--baseline-metrics", &baseline));
    }
    run_pipeline(&ir_path, &extra)
}

#[test]
fn policy_metric_guards_absolute_ratio_and_cannot_judge() {
    // Absolute `le` pass with a METRIC line.
    let pass = run_metric_case(
        &tmp_fresh("metric-pass"),
        "pass",
        "echo 'METRIC p99_ms 12.5'",
        guard("p99_ms", "le", 20.0),
        None,
    );
    assert_eq!(pass.code, 0, "stderr={}", pass.stderr);
    let pass_plan = parse_json_output(&pass);
    assert_eq!(stage_json(&pass_plan, "m")["status"], "accepted");
    assert!((metric_value(&pass_plan, "p99_ms") - 12.5).abs() < 1e-9);
    assert_eq!(pass_plan["metrics"][0]["source"], json!("metric_line"));

    // Absolute bound regression -> metric_regression + exit 1.
    let regress = run_metric_case(
        &tmp_fresh("metric-regress"),
        "regress",
        "echo 'METRIC p99_ms 99'",
        guard("p99_ms", "le", 20.0),
        None,
    );
    assert_eq!(regress.code, 1);
    let regress_plan = parse_json_output(&regress);
    assert_eq!(
        stage_json(&regress_plan, "m")["status"],
        "metric_regression"
    );
    assert_eq!(regress_plan["overall"], "rejected");

    // Baseline ratio pass (104 <= 100 * 1.05).
    let ratio_pass = run_metric_case(
        &tmp_fresh("metric-ratio-pass"),
        "ratio-pass",
        "echo 'METRIC p99_ms 104'",
        guard("p99_ms", "le_baseline_ratio", 1.05),
        Some(r#"{"p99_ms": 100}"#),
    );
    assert_eq!(ratio_pass.code, 0, "stderr={}", ratio_pass.stderr);
    assert_eq!(
        stage_json(&parse_json_output(&ratio_pass), "m")["status"],
        "accepted"
    );

    // Baseline ratio regression (106 > 105).
    let ratio_fail = run_metric_case(
        &tmp_fresh("metric-ratio-fail"),
        "ratio-fail",
        "echo 'METRIC p99_ms 106'",
        guard("p99_ms", "le_baseline_ratio", 1.05),
        Some(r#"{"p99_ms": 100}"#),
    );
    assert_eq!(ratio_fail.code, 1);
    assert_eq!(
        stage_json(&parse_json_output(&ratio_fail), "m")["status"],
        "metric_regression"
    );

    // Missing metric evidence -> cannot_judge + exit 6.
    let missing = run_metric_case(
        &tmp_fresh("metric-missing"),
        "missing",
        "echo no metric evidence here",
        guard("p99_ms", "le", 20.0),
        None,
    );
    assert_eq!(missing.code, 6, "stderr={}", missing.stderr);
    let missing_plan = parse_json_output(&missing);
    assert_eq!(stage_json(&missing_plan, "m")["status"], "cannot_judge");
    assert_eq!(missing_plan["overall"], "cannot_judge");

    // Ratio guard without the named baseline key -> cannot_judge.
    let no_baseline = run_metric_case(
        &tmp_fresh("metric-no-baseline"),
        "no-baseline",
        "echo 'METRIC p99_ms 100'",
        guard("p99_ms", "le_baseline_ratio", 1.05),
        Some(r#"{"other_metric": 1}"#),
    );
    assert_eq!(no_baseline.code, 6);
    assert_eq!(
        stage_json(&parse_json_output(&no_baseline), "m")["status"],
        "cannot_judge"
    );

    // Line-format baseline file (`NAME=VALUE`) is accepted via the CLI.
    let line_baseline = run_metric_case(
        &tmp_fresh("metric-line-baseline"),
        "line-baseline",
        "echo 'METRIC p99_ms 104'",
        guard("p99_ms", "le_baseline_ratio", 1.05),
        Some("p99_ms=100\n# a comment\n"),
    );
    assert_eq!(line_baseline.code, 0, "stderr={}", line_baseline.stderr);

    // Ambiguous distinct observations -> cannot_judge.
    let ambiguous = run_metric_case(
        &tmp_fresh("metric-ambiguous"),
        "ambiguous",
        "echo 'METRIC p99_ms 1'; echo 'METRIC p99_ms 2'",
        guard("p99_ms", "le", 100.0),
        None,
    );
    assert_eq!(ambiguous.code, 6);
    assert_eq!(
        stage_json(&parse_json_output(&ambiguous), "m")["status"],
        "cannot_judge"
    );
}

/// Each metric sub-case gets its own TempDir so labels never collide.
fn tmp_fresh(label: &str) -> TempDir {
    TempDir::new(label)
}

#[test]
fn policy_quorum_post_pass() {
    let tmp = TempDir::new("policy-quorum");
    let platform = write_loose_platform(&tmp);

    let workers = |fail_id: Option<&str>| -> Vec<Value> {
        ["w1", "w2", "w3"]
            .iter()
            .map(|id| {
                if Some(*id) == fail_id {
                    stage(
                        id,
                        "build",
                        &[],
                        &[],
                        "none",
                        30,
                        command_action(&["sh", "-c", "echo worker-failed; exit 1"]),
                        vec![],
                    )
                } else {
                    stage(
                        id,
                        "build",
                        &[],
                        &[],
                        "none",
                        30,
                        builtin_action("pass"),
                        vec![],
                    )
                }
            })
            .collect()
    };

    // All three workers pass; quorum 3/3 on `q` -> pipeline passes and the
    // quorum reason is recorded as accepted.
    let mut ok_stages = workers(None);
    ok_stages.push(stage(
        "q",
        "judge",
        &["w1", "w2", "w3"],
        &[],
        "none",
        30,
        builtin_action("pass"),
        vec![json!({"kind": "quorum", "required": 3, "stages": ["w1", "w2", "w3"]})],
    ));
    let ok_ir = base_ir(
        "quorum-ok",
        loose_floor(),
        vec![],
        ok_stages,
        &["w1", "w2", "w3", "q"],
    );
    let ok_path = write_ir(&tmp, "quorum-ok.json", &ok_ir);
    let ok_out = run_pipeline(&ok_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(ok_out.code, 0, "stderr={}", ok_out.stderr);
    let ok_plan = parse_json_output(&ok_out);
    assert_eq!(ok_plan["overall"], "passed");
    let q_ok = stage_json(&ok_plan, "q");
    assert_eq!(q_ok["status"], "accepted");
    assert!(q_ok["reasons"].as_array().unwrap().iter().any(|r| {
        r["combinator"] == "quorum" && r["message"].as_str().unwrap_or("").contains("quorum 3/3")
    }));

    // w2 fails but quorum requires only 2/3: `q` stays accepted with an
    // accepted quorum reason; the pipeline is still rejected because w2 is.
    let mut partial_stages = workers(Some("w2"));
    partial_stages.push(stage(
        "q",
        "judge",
        &["w1", "w2", "w3"],
        &[],
        "none",
        30,
        builtin_action("pass"),
        vec![json!({"kind": "quorum", "required": 2, "stages": ["w1", "w2", "w3"]})],
    ));
    let partial_ir = base_ir(
        "quorum-partial",
        loose_floor(),
        vec![],
        partial_stages,
        &["w1", "w2", "w3", "q"],
    );
    let partial_path = write_ir(&tmp, "quorum-partial.json", &partial_ir);
    let partial_out = run_pipeline(&partial_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(partial_out.code, 1);
    let partial_plan = parse_json_output(&partial_out);
    assert_eq!(stage_json(&partial_plan, "w2")["status"], "rejected");
    let q_partial = stage_json(&partial_plan, "q");
    assert_eq!(q_partial["status"], "accepted");
    assert!(q_partial["reasons"].as_array().unwrap().iter().any(|r| {
        r["combinator"] == "quorum"
            && r["verdict"] == "accepted"
            && r["message"].as_str().unwrap_or("").contains("quorum 2/3")
    }));

    // Quorum requires 3/3 while w2 fails: `q` is downgraded to rejected.
    let mut failed_quorum_stages = workers(Some("w2"));
    failed_quorum_stages.push(stage(
        "q",
        "judge",
        &["w1", "w2", "w3"],
        &[],
        "none",
        30,
        builtin_action("pass"),
        vec![json!({"kind": "quorum", "required": 3, "stages": ["w1", "w2", "w3"]})],
    ));
    let failed_quorum_ir = base_ir(
        "quorum-failed",
        loose_floor(),
        vec![],
        failed_quorum_stages,
        &["w1", "w2", "w3", "q"],
    );
    let failed_quorum_path = write_ir(&tmp, "quorum-failed.json", &failed_quorum_ir);
    let failed_quorum_out = run_pipeline(&failed_quorum_path, &[flag("--trust-floor", &platform)]);
    assert_eq!(failed_quorum_out.code, 1);
    let failed_quorum_plan = parse_json_output(&failed_quorum_out);
    let q_failed = stage_json(&failed_quorum_plan, "q");
    assert_eq!(q_failed["status"], "rejected");
    assert!(
        q_failed["reason"]
            .as_str()
            .unwrap_or("")
            .contains("quorum 2/3")
    );
}

// ---------------------------------------------------------------------------
// Group 5: plugin registry E2E, hot reload, pins, confinement
// ---------------------------------------------------------------------------

const SH_PLUGIN_V1: &str = r#"#!/bin/sh
printf 'sh-plugin-v1 args:[%s] attempt:%s\n' "$*" "$SPAWN_GATE_ATTEMPT"
echo "METRIC sh_metric 1"
"#;

const SH_PLUGIN_V2: &str = r#"#!/bin/sh
echo 'sh-plugin-v2-swapped'
echo "METRIC sh_metric 3"
"#;

const SH_PLUGIN_V3: &str = r"#!/bin/sh
echo 'sh-plugin-v3-reloaded'
";

const PY_PLUGIN_V1: &str = r"#!/usr/bin/python3
import sys
print('py-plugin-v1 args:', sys.argv[1:])
print('METRIC py_metric 2')
";

#[test]
fn plugin_sh_and_python_e2e_hot_reload_and_sha_pins() {
    let tmp = TempDir::new("plugin-e2e");
    let plugins = tmp.mkdir("plugins");

    let sh_path = tmp.write_bytes("plugins/echo.sh", SH_PLUGIN_V1.as_bytes());
    set_executable(&sh_path);
    let py_path = tmp.write_bytes("plugins/pyplug.py", PY_PLUGIN_V1.as_bytes());
    set_executable(&py_path);

    let sha_sh_v1 = sha256_file(&sh_path).expect("sha sh v1");
    let sha_py_v1 = sha256_file(&py_path).expect("sha py v1");
    assert_eq!(sha_sh_v1.len(), 64);
    assert_eq!(sha_py_v1.len(), 64);

    let platform = write_loose_platform(&tmp);

    // Unpinned registry: real POSIX-sh and absolute-shebang Python plugins
    // executed by the binary through the direct confined executor.
    let ir = plugin_pipeline_ir(
        "plugin-hot",
        &[
            plugin_def("sh-plugin", "executable", "echo.sh", None),
            plugin_def("py-plugin", "executable", "pyplug.py", None),
        ],
        &[
            plugin_stage(
                "psh",
                "sh-plugin",
                &["hello", "world"],
                vec![guard("sh_metric", "le", 10.0)],
            ),
            plugin_stage(
                "ppy",
                "py-plugin",
                &["py-arg"],
                vec![guard("py_metric", "le", 10.0)],
            ),
        ],
        &["psh", "ppy"],
    );
    let ir_path = write_ir(&tmp, "plugin-hot.json", &ir);

    let out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &plugins),
        ],
    );
    assert_eq!(out.code, 0, "stderr={}\nstdout={}", out.stderr, out.stdout);
    let plan = parse_json_output(&out);
    assert_eq!(plan["overall"], "passed");

    let psh = stage_json(&plan, "psh");
    assert_eq!(psh["status"], "accepted");
    assert!(
        text(psh, "stdout_preview").contains("sh-plugin-v1"),
        "preview={}",
        psh["stdout_preview"]
    );
    assert!(text(psh, "stdout_preview").contains("args:[hello world]"));
    assert!(text(psh, "stdout_preview").contains("attempt:1"));
    assert!((metric_value(&plan, "sh_metric") - 1.0).abs() < 1e-9);

    let ppy = stage_json(&plan, "ppy");
    assert_eq!(ppy["status"], "accepted");
    assert!(
        text(ppy, "stdout_preview").contains("py-plugin-v1"),
        "preview={}",
        ppy["stdout_preview"]
    );
    assert!(text(ppy, "stdout_preview").contains("py-arg"));
    assert!((metric_value(&plan, "py_metric") - 2.0).abs() < 1e-9);

    // Hot swap the shell plugin between CLI invocations: the fresh registry
    // per `pipeline-run` reflects the new contents immediately.
    fs::write(&sh_path, SH_PLUGIN_V2.as_bytes()).expect("swap v2");
    set_executable(&sh_path);
    let sha_sh_v2 = sha256_file(&sh_path).expect("sha sh v2");

    let swapped = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &plugins),
        ],
    );
    assert_eq!(swapped.code, 0, "stderr={}", swapped.stderr);
    let swapped_plan = parse_json_output(&swapped);
    let psh_v2 = stage_json(&swapped_plan, "psh");
    assert!(text(psh_v2, "stdout_preview").contains("sh-plugin-v2-swapped"));
    assert!(!text(psh_v2, "stdout_preview").contains("sh-plugin-v1"));
    assert!((metric_value(&swapped_plan, "sh_metric") - 3.0).abs() < 1e-9);

    // Library hot-reload API: snapshot fingerprint changes and the new SHA is
    // served; an unchanged reload reports false.
    let parsed =
        parse_pipeline_ir(&serde_json::to_string(&ir).expect("serialize ir")).expect("parse ir");
    let mut registry =
        PluginRegistry::load_from_dir(&plugins, &parsed.plugins).expect("load registry at v2");
    assert_eq!(
        registry.get("sh-plugin").and_then(|p| p.sha256.clone()),
        Some(sha_sh_v2.clone())
    );

    fs::write(&sh_path, SH_PLUGIN_V3.as_bytes()).expect("swap v3");
    set_executable(&sh_path);
    let sha_sh_v3 = sha256_file(&sh_path).expect("sha sh v3");
    assert!(registry.reload_if_changed().expect("reload v3"));
    assert_eq!(
        registry.get("sh-plugin").and_then(|p| p.sha256.clone()),
        Some(sha_sh_v3.clone())
    );
    assert!(!registry.reload_if_changed().expect("reload unchanged"));

    // A stale SHA pin against tampered contents is rejected at registry load
    // with exit 1 and no outcome JSON on stdout.
    let pinned_ir = plugin_pipeline_ir(
        "plugin-pinned",
        &[plugin_def(
            "sh-plugin",
            "executable",
            "echo.sh",
            Some(&sha_sh_v2),
        )],
        &[plugin_stage("psh", "sh-plugin", &[], vec![])],
        &["psh"],
    );
    let pinned_path = write_ir(&tmp, "plugin-pinned.json", &pinned_ir);
    let tampered = run_pipeline(
        &pinned_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &plugins),
        ],
    );
    assert_eq!(tampered.code, 1);
    assert!(
        tampered.stderr.contains("sha256 mismatch"),
        "stderr={}",
        tampered.stderr
    );
    assert!(tampered.stdout.is_empty());

    // A failed hot reload (pin no longer matches) wraps Reload and leaves the
    // previously loaded registry snapshot intact.
    let good_pin_ir = plugin_pipeline_ir(
        "plugin-good-pin",
        &[plugin_def(
            "sh-plugin",
            "executable",
            "echo.sh",
            Some(&sha_sh_v3),
        )],
        &[plugin_stage("psh", "sh-plugin", &[], vec![])],
        &["psh"],
    );
    let good_parsed =
        parse_pipeline_ir(&serde_json::to_string(&good_pin_ir).expect("serialize good ir"))
            .expect("parse good ir");
    let mut pinned_registry =
        PluginRegistry::load_from_dir(&plugins, &good_parsed.plugins).expect("load pinned v3");
    assert_eq!(
        pinned_registry
            .get("sh-plugin")
            .and_then(|p| p.sha256.clone()),
        Some(sha_sh_v3.clone())
    );
    fs::write(&sh_path, b"#!/bin/sh\necho tampered-after-pin\n").expect("tamper v4");
    set_executable(&sh_path);
    let reload_error = pinned_registry
        .reload_if_changed()
        .expect_err("tampered reload must fail");
    assert!(matches!(
        reload_error,
        spawn_gate::framework::PluginError::Reload { .. }
    ));
    assert_eq!(
        pinned_registry
            .get("sh-plugin")
            .and_then(|p| p.sha256.clone()),
        Some(sha_sh_v3.clone())
    );
}

#[test]
fn plugin_confinement_symlink_traversal_and_exec_bit() {
    let tmp = TempDir::new("plugin-confinement");
    let platform = write_loose_platform(&tmp);

    // Symlink escaping the plugin directory -> Escape (CLI rc1 + library).
    let escape_dir = tmp.mkdir("escape-dir");
    let link_path = escape_dir.join("evil.sh");
    std::os::unix::fs::symlink("/etc/hostname", &link_path).expect("create symlink");
    let symlink_pipeline = plugin_pipeline_ir(
        "escape",
        &[plugin_def("evil", "executable", "evil.sh", None)],
        &[plugin_stage("s", "evil", &[], vec![])],
        &["s"],
    );
    let escape_path = write_ir(&tmp, "escape.json", &symlink_pipeline);
    let escape_out = run_pipeline(
        &escape_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &escape_dir),
        ],
    );
    assert_eq!(escape_out.code, 1);
    assert!(
        escape_out.stderr.contains("escapes plugin directory"),
        "stderr={}",
        escape_out.stderr
    );
    let escape_parsed =
        parse_pipeline_ir(&serde_json::to_string(&symlink_pipeline).expect("serialize escape ir"))
            .expect("parse escape ir");
    let escape_error = PluginRegistry::load_from_dir(&escape_dir, &escape_parsed.plugins)
        .expect_err("symlink escape must be rejected");
    assert!(matches!(
        escape_error,
        spawn_gate::framework::PluginError::Escape { .. }
    ));

    // A literal `..` entrypoint is rejected by IR validation (rc2) before the
    // registry is ever consulted.
    let traversal_ir = plugin_pipeline_ir(
        "traversal-plugin",
        &[plugin_def("t", "executable", "../outside.sh", None)],
        &[plugin_stage("s", "t", &[], vec![])],
        &["s"],
    );
    let traversal_path = write_ir(&tmp, "traversal-plugin.json", &traversal_ir);
    let traversal_out = run_pipeline(
        &traversal_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &escape_dir),
        ],
    );
    assert_eq!(traversal_out.code, 2);
    assert!(
        traversal_out.stderr.contains("unsafe path"),
        "stderr={}",
        traversal_out.stderr
    );

    // Regular file without any execute bit -> NotExecutable rc1.
    let noexec_dir = tmp.mkdir("noexec-dir");
    let noexec_path = noexec_dir.join("noexec.sh");
    fs::write(&noexec_path, b"#!/bin/sh\necho hi\n").expect("write noexec");
    fs::set_permissions(&noexec_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    let noexec_pipeline = plugin_pipeline_ir(
        "noexec",
        &[plugin_def("ne", "executable", "noexec.sh", None)],
        &[plugin_stage("s", "ne", &[], vec![])],
        &["s"],
    );
    let noexec_path_doc = write_ir(&tmp, "noexec.json", &noexec_pipeline);
    let noexec_out = run_pipeline(
        &noexec_path_doc,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &noexec_dir),
        ],
    );
    assert_eq!(noexec_out.code, 1);
    assert!(
        noexec_out.stderr.contains("not executable"),
        "stderr={}",
        noexec_out.stderr
    );

    // Missing plugin directory -> DirectoryUnreadable maps to exit 2.
    let missing_dir = tmp.path().join("does-not-exist");
    let missing_out = run_pipeline(
        &escape_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &missing_dir),
        ],
    );
    assert_eq!(missing_out.code, 2);
    assert!(
        missing_out.stderr.contains("not readable"),
        "stderr={}",
        missing_out.stderr
    );
}

#[test]
fn http_judge_ssrf_validation_and_local_cannot_judge() {
    // Valid endpoints pass the scheme/SSRF validator; loopback/metadata/
    // non-HTTP schemes are rejected.
    assert!(validate_http_judge_endpoint("j", "https://judge.example.com/hook").is_ok());
    assert!(validate_http_judge_endpoint("j", "http://10.0.0.5:9000/j").is_ok());
    for bad in [
        "http://127.0.0.1:9/j",
        "http://localhost:9/j",
        "http://[::1]/j",
        "http://169.254.169.254/latest/meta-data",
        "ftp://example.com/",
        "not-a-url",
    ] {
        assert!(
            validate_http_judge_endpoint("j", bad).is_err(),
            "expected SSRF rejection for {bad}"
        );
    }

    let tmp = TempDir::new("http-judge");
    let platform = write_loose_platform(&tmp);
    let plugin_dir = tmp.mkdir("plugins");

    // A valid public HTTPS judge declaration loads (no filesystem entrypoint)
    // but the local runtime does not perform HTTP judging: the stage is
    // CannotJudge and the pipeline exits 6.
    let ok_ir = plugin_pipeline_ir(
        "http-ok",
        &[json!({
            "name": "judge",
            "kind": "http_judge",
            "entrypoint": "https://judge.example.com/v1",
            "capabilities": ["judge"],
            "sha256": null,
        })],
        &[plugin_stage("j", "judge", &[], vec![])],
        &["j"],
    );
    let ok_path = write_ir(&tmp, "http-ok.json", &ok_ir);
    let ok_out = run_pipeline(
        &ok_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &plugin_dir),
        ],
    );
    assert_eq!(ok_out.code, 6, "stderr={}", ok_out.stderr);
    let ok_plan = parse_json_output(&ok_out);
    assert_eq!(ok_plan["overall"], "cannot_judge");
    let judge = stage_json(&ok_plan, "j");
    assert_eq!(judge["status"], "cannot_judge");
    assert!(
        judge["reason"]
            .as_str()
            .unwrap_or("")
            .contains("http_judge"),
        "reason={}",
        judge["reason"]
    );

    // An SSRF endpoint is rejected while loading the registry -> exit 1.
    let bad_ir = plugin_pipeline_ir(
        "http-bad",
        &[json!({
            "name": "judge",
            "kind": "http_judge",
            "entrypoint": "http://localhost:9000",
            "capabilities": [],
            "sha256": null,
        })],
        &[plugin_stage("j", "judge", &[], vec![])],
        &["j"],
    );
    let bad_path = write_ir(&tmp, "http-bad.json", &bad_ir);
    let bad_out = run_pipeline(
        &bad_path,
        &[
            flag("--trust-floor", &platform),
            flag("--plugin-dir", &plugin_dir),
        ],
    );
    assert_eq!(bad_out.code, 1);
    assert!(
        bad_out.stderr.contains("http_judge plugin") && bad_out.stderr.contains("rejected"),
        "stderr={}",
        bad_out.stderr
    );
}

// ---------------------------------------------------------------------------
// Verdict output contract and the static_audit builtin
// ---------------------------------------------------------------------------

#[test]
fn verdict_out_bytes_match_stdout_and_write_failure_exits_3() {
    let tmp = TempDir::new("verdict-out");
    let platform = write_loose_platform(&tmp);
    let ir = base_ir(
        "verdict-pipe",
        loose_floor(),
        vec![],
        vec![stage(
            "ok",
            "build",
            &[],
            &[],
            "none",
            30,
            builtin_action("pass"),
            vec![],
        )],
        &["ok"],
    );
    let ir_path = write_ir(&tmp, "verdict.json", &ir);
    let verdict_path = tmp.path().join("verdict-file.json");

    let out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--verdict-out", &verdict_path),
        ],
    );
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let verdict_bytes = fs::read(&verdict_path).expect("verdict file written");
    // write_verdict_atomic writes the same pretty JSON plus one trailing
    // newline that println! also emits, so the bytes are identical to stdout.
    assert_eq!(verdict_bytes, out.stdout.as_bytes());
    let verdict: Value = serde_json::from_slice(&verdict_bytes).expect("verdict JSON");
    assert_eq!(verdict["kind"], "spawn_gate_pipeline_run");
    assert_eq!(verdict["overall"], "passed");

    // Destination whose parent is a regular file -> atomic write fails -> 3.
    let blocker = tmp.write_str("blocker-file", "i am a regular file\n");
    let bad_verdict = blocker.join("verdict.json");
    let bad_out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--verdict-out", &bad_verdict),
        ],
    );
    assert_eq!(bad_out.code, 3);
    assert!(
        bad_out.stderr.contains("failed to write verdict-out"),
        "stderr={}",
        bad_out.stderr
    );
}

#[test]
fn static_audit_builtin_enforces_effective_protected_paths() {
    let tmp = TempDir::new("static-audit");
    let platform = write_loose_platform(&tmp);
    let floor = floor_json("none", false, false, 3600, &["scripts/rsi/gate.sh"]);
    let ir = base_ir(
        "audit-pipe",
        floor,
        vec![],
        vec![stage(
            "audit",
            "static_audit",
            &[],
            &[],
            "none",
            30,
            builtin_action("static_audit"),
            vec![],
        )],
        &["audit"],
    );
    let ir_path = write_ir(&tmp, "audit.json", &ir);

    let protected_changed = tmp.write_str("changed-protected.txt", "scripts/rsi/gate.sh\n");
    let violation_out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &protected_changed),
        ],
    );
    assert_eq!(violation_out.code, 1, "stderr={}", violation_out.stderr);
    let violation_plan = parse_json_output(&violation_out);
    let audit = stage_json(&violation_plan, "audit");
    assert_eq!(audit["status"], "rejected");
    assert!(text(audit, "stdout_preview").contains("static_audit"));
    assert!(text(audit, "stdout_preview").contains("scripts/rsi/gate.sh"));

    let clean_changed = tmp.write_str("changed-clean.txt", "src/main.rs\n");
    let clean_out = run_pipeline(
        &ir_path,
        &[
            flag("--trust-floor", &platform),
            flag("--changed-nul", &clean_changed),
        ],
    );
    assert_eq!(clean_out.code, 0, "stderr={}", clean_out.stderr);
    let clean_plan = parse_json_output(&clean_out);
    let clean_audit = stage_json(&clean_plan, "audit");
    assert_eq!(clean_audit["status"], "accepted");
    assert!(text(clean_audit, "stdout_preview").contains("clear of the effective trust floor"));
}

// ---------------------------------------------------------------------------
// Optional real-bwrap strict sandbox probe (self-skips on the known host
// FHS-audit block; mirrors tests/run_spec_cli.rs preflight convention)
// ---------------------------------------------------------------------------

fn find_bwrap() -> Option<PathBuf> {
    for candidate in [
        "/home/tiger/.local/bin/bwrap",
        "/usr/local/bin/bwrap",
        "/usr/bin/bwrap",
        "/bin/bwrap",
    ] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

fn is_unreadable_fhs_audit_block(detail: &str) -> bool {
    detail.contains("while auditing a mounted tree for Unix sockets")
        && detail.contains("permission denied")
}

/// Preflight the exact bwrap plan the CLI executor builds. `None` means real
/// sandbox execution is possible; `Some(reason)` is the known host pollution
/// block (test self-skips). Any other planning error is a real regression.
fn live_sandbox_block_reason() -> Option<String> {
    let bwrap = find_bwrap()?;
    let tmp = TempDir::new("bwrap-preflight");
    let tree = tmp.mkdir("tree");
    let home = tmp.mkdir("home");
    let profile = SandboxProfile::gate_scenario(
        &tree,
        &home,
        &[],
        None,
        None,
        vec!["sh".to_string(), "probe.sh".to_string()],
    )
    .expect("preflight profile validates");
    let backend = BwrapBackend {
        bwrap_program: bwrap,
        systemd_scope: false,
        ..BwrapBackend::default()
    };
    match backend.plan(&profile) {
        Ok(_) => None,
        Err(SandboxError::BackendValidation(detail)) if is_unreadable_fhs_audit_block(&detail) => {
            Some(detail)
        }
        Err(other) => panic!("unexpected preflight bwrap plan error: {other}"),
    }
}

#[test]
fn strict_sandbox_stage_runs_under_bwrap_or_self_skips() {
    if let Some(block) = live_sandbox_block_reason() {
        eprintln!("DYNAMIC_FRAMEWORK_LIVE_SKIP: bwrap plan blocked on this host: {block}");
        return;
    }

    let tmp = TempDir::new("bwrap-live");
    // The IR floor matches the built-in secure platform default (strict +
    // audits on + 3600s), so no --trust-floor override is needed.
    let floor = floor_json("strict", true, true, 3600, &[]);
    let ir = base_ir(
        "bwrap-live",
        floor,
        vec![],
        vec![stage(
            "strict-one",
            "build",
            &[],
            &[],
            "strict",
            60,
            command_action(&["sh", "-c", "echo BWRAP_DYNAMIC_OK; uname -s"]),
            vec![],
        )],
        &["strict-one"],
    );
    let ir_path = write_ir(&tmp, "bwrap.json", &ir);

    let out = run_pipeline(&ir_path, &[]);
    assert_eq!(out.code, 0, "stderr={}\nstdout={}", out.stderr, out.stdout);
    let plan = parse_json_output(&out);
    let stage_record = stage_json(&plan, "strict-one");
    assert_eq!(stage_record["status"], "accepted");
    assert!(
        text(stage_record, "stdout_preview").contains("BWRAP_DYNAMIC_OK"),
        "preview={}",
        stage_record["stdout_preview"]
    );
}
