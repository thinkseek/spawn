//! Integration tests for the Dynamic Gate Pipeline DSL (Wave 4 Track 4A).
//!
//! Covers, against the public `spawn_dsl::pipeline` API and the compiled
//! `spawn-dsl` CLI:
//!
//! - the three committed realistic specs compile and their byte-for-byte
//!   golden `GatePipelineIr` v1 artifacts are stable and contract-shaped
//!   (key order, internally-tagged enums, deterministic topo order);
//! - serde round-trips of the shared IR (the Track 4B consumer contract);
//! - grammar forms: defaults, comma/adjacent call args, every combinator and
//!   metric operator;
//! - fail-closed diagnostics: cycles with exact chains, unknown refs,
//!   duplicate ids, numeric bounds, SHA-256 shape, path traversal/control
//!   hygiene, trust-floor weakening, the static-audit requirement, version;
//! - AST-level teeth for `NaN`/infinity/zero/negative metric values that the
//!   source grammar cannot spell;
//! - the CLI `pipeline compile` / `pipeline check` exit-code and drift
//!   contract, including end-to-end checks of every committed golden.

#![allow(missing_docs)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use spawn_dsl::DslError;
use spawn_dsl::pipeline::{
    ActionAst, ActionIr, CombinatorAst, ConcurrencyIr, GatePipelineIr, MetricOp, MetricOpIr,
    PipelineAst, PluginKindIr, PolicyCombinatorIr, PolicyDefAst, SandboxIr, SandboxLevel, Spanned,
    StageAst, StageKind, StageKindIr, StagePolicyAst, TrustFloorAst, check_pipeline, compile_ir,
    compile_pipeline, parse_pipeline, render_pipeline_json,
};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn spanned<T>(value: T) -> Spanned<T> {
    Spanned::new(value, spawn_dsl::Span::default())
}

const FLOOR_STRICT: &str = r#"
    trust_floor {
        protected_paths = ["crates/", "specs/"];
        min_sandbox = "strict";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
"#;

/// Wrap declarations and stage blocks in a complete pipeline document with
/// the strict default floor.
fn doc(decls: &str, stages: &str) -> String {
    format!("pipeline \"test-pipeline\" version 1 {{{FLOOR_STRICT}\n{decls}\n{stages}\n}}\n")
}

fn builtin_stage(id: &str) -> String {
    format!(
        "stage \"{id}\" {{\n        kind = \"build\";\n        timeout_s = 10;\n        action = builtin(\"ok\");\n    }}"
    )
}

fn stage_with_action(action_call: &str) -> String {
    format!(
        "stage \"s1\" {{\n        kind = \"build\";\n        timeout_s = 10;\n        action = {action_call};\n    }}"
    )
}

fn expect_compile_err(src: &str) -> DslError {
    compile_pipeline(src).expect_err("a rejected pipeline must return Err")
}

fn assert_rejected(src: &str, needle: &str) {
    let err = expect_compile_err(src);
    assert!(
        err.message.contains(needle),
        "expected diagnostic containing `{needle}`, got: {}",
        err.message
    );
    assert!(
        err.to_string().contains(':'),
        "Display should render `line:col: message`, got: {err}"
    );
}

/// Assert that `keys` appear in `haystack` in the given order (each searched
/// after the previous match), which pins the serde struct field order that
/// Track 4B's schema depends on.
fn assert_key_order(haystack: &str, keys: &[&str]) {
    let mut cursor = 0usize;
    for key in keys {
        let relative = haystack[cursor..]
            .find(key)
            .unwrap_or_else(|| panic!("key `{key}` not found after byte offset {cursor}"));
        cursor += relative + key.len();
    }
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_spawn-dsl"))
        .args(args)
        .output()
        .expect("spawn-dsl binary should execute")
}

/// Test-owned scratch directory removed on drop (Rust-side cleanup of the
/// temp tree this test created; no shell recursion is involved).
struct CliSandbox {
    dir: PathBuf,
}

impl CliSandbox {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("w4-pipeline-cli-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create cli sandbox");
        Self { dir }
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        fs::write(&path, contents).expect("write sandbox file");
        path
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Committed specs and golden artifacts
// ---------------------------------------------------------------------------

#[test]
fn repo_pipeline_specs_match_committed_golden_ir_byte_for_byte() {
    let root = repo_root();
    let pipe_dir = root.join("specs/pipelines");
    let gen_dir = root.join("specs/generated/pipelines");

    let mut stems = Vec::new();
    for entry in fs::read_dir(&pipe_dir).expect("read specs/pipelines") {
        let path = entry.expect("directory entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("pipeline") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("spec stem");
        stems.push(stem.to_string());

        let src = fs::read_to_string(&path).expect("read .pipeline spec");
        let bundle = compile_pipeline(&src).expect("committed repo spec must compile");
        let committed = fs::read_to_string(gen_dir.join(format!("{stem}.ir.json")))
            .expect("committed golden IR artifact");

        assert_eq!(
            committed, bundle.ir_json,
            "GatePipelineIr drift for {stem}.pipeline"
        );
        assert!(
            committed.ends_with("}\n"),
            "golden artifact must be pretty JSON plus one trailing newline"
        );
        assert_eq!(bundle.ir.schema_version, 1);
        assert_eq!(bundle.ir.version, 1);
    }

    stems.sort();
    assert_eq!(
        stems.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["polyglot-service", "spawn-rust", "web-frontend"]
    );
}

// One coverage matrix over all three committed specs: topology, source order,
// sorted maps, every combinator/operator lowering, and sha/null pins.
#[test]
#[allow(clippy::too_many_lines)]
fn golden_contract_shape_topology_and_deterministic_maps() {
    let root = repo_root();
    let load = |stem: &str| {
        let src = fs::read_to_string(root.join(format!("specs/pipelines/{stem}.pipeline")))
            .expect("read spec");
        compile_pipeline(&src).expect("compile spec")
    };

    let rust = load("spawn-rust");
    assert_eq!(
        rust.ir.topo_order,
        vec![
            "rust-static-audit",
            "rust-build",
            "rust-cargo-tests",
            "rust-latency-bench",
            "rust-queue-core",
            "rust-red-green"
        ]
    );
    assert_eq!(
        rust.ir
            .stages
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "rust-static-audit",
            "rust-build",
            "rust-cargo-tests",
            "rust-queue-core",
            "rust-red-green",
            "rust-latency-bench"
        ]
    );
    // `policies` is a BTreeMap: wire keys are sorted regardless of source order.
    assert_eq!(
        rust.ir
            .policies
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "rust_audit_policy",
            "rust_latency_policy",
            "rust_red_green_policy",
            "rust_test_policy"
        ]
    );
    // `env` is a BTreeMap too (uppercase keys sort before lowercase).
    let audit = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-static-audit")
        .expect("audit stage");
    assert_eq!(
        audit.env.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["CARGO_TARGET_DIR", "RUSTUP_TOOLCHAIN"]
    );
    // Named policy chains are flattened into the referencing stage.
    let tests = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-cargo-tests")
        .expect("tests stage");
    assert_eq!(tests.policy.len(), 3);
    assert!(matches!(
        tests.policy[0],
        PolicyCombinatorIr::PassKOfN { k: 3, n: 3 }
    ));
    assert!(matches!(
        tests.policy[1],
        PolicyCombinatorIr::RetryOnFlake { max_retries: 1 }
    ));
    assert!(matches!(
        &tests.policy[2],
        PolicyCombinatorIr::MetricGuard {
            metric,
            op: MetricOpIr::GeBaselineRatio,
            value
        } if metric == "rust_test_count" && (*value - 0.98).abs() < 1e-12
    ));
    // Real SHA-256 pins survive lowering.
    let clippy_plugin = rust
        .ir
        .plugins
        .iter()
        .find(|p| p.name == "rust-clippy-runner")
        .expect("clippy plugin");
    assert_eq!(
        clippy_plugin.sha256.as_deref(),
        Some("c4752128bc1086419fde550ca63841e0abec0dbe6b07231bcdb67a49af085ca3")
    );
    assert_eq!(clippy_plugin.kind, PluginKindIr::Executable);

    let web = load("web-frontend");
    assert_eq!(
        web.ir.topo_order,
        vec![
            "web-typecheck",
            "web-build-bundle",
            "web-unit-tests",
            "web-toolchain-gate",
            "web-bundle-size-judge"
        ]
    );
    let judge = web
        .ir
        .plugins
        .iter()
        .find(|p| p.name == "web-bundle-judge")
        .expect("bundle judge plugin");
    assert_eq!(judge.kind, PluginKindIr::HttpJudge);
    assert!(
        judge.sha256.is_none(),
        "unpinned http judge serializes null"
    );
    let bundle_stage = web
        .ir
        .stages
        .iter()
        .find(|s| s.id == "web-build-bundle")
        .expect("bundle stage");
    assert!(matches!(
        bundle_stage.policy.as_slice(),
        [PolicyCombinatorIr::PassKOfN { k: 1, n: 1 }]
    ));

    let poly = load("polyglot-service");
    assert_eq!(
        poly.ir.topo_order,
        vec![
            "go-hot-reload",
            "py-hot-reload",
            "rust-hot-reload",
            "quorum-judge"
        ]
    );
    // Quorum stage list preserves authored order (not topo/lex order).
    let quorum_policy = &poly.ir.policies["poly_quorum_policy"];
    let quorum_stages = match &quorum_policy[0] {
        PolicyCombinatorIr::Quorum { required, stages } => {
            assert_eq!(*required, 2);
            stages.iter().map(String::as_str).collect::<Vec<_>>()
        }
        other => panic!("expected quorum combinator, got {other:?}"),
    };
    assert_eq!(
        quorum_stages,
        vec!["py-hot-reload", "go-hot-reload", "rust-hot-reload"]
    );
    assert!(matches!(
        &quorum_policy[1],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::Le, value, .. }
            if (*value - 250.0).abs() < 1e-12
    ));
    assert!(matches!(
        &quorum_policy[2],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::Ge, value, .. }
            if (*value - 0.95).abs() < 1e-12
    ));
    // The judge stage carries the flattened chain including the quorum.
    let judge_stage = poly
        .ir
        .stages
        .iter()
        .find(|s| s.id == "quorum-judge")
        .expect("quorum judge stage");
    assert_eq!(judge_stage.policy.len(), 3);
    assert_eq!(judge_stage.sandbox, SandboxIr::Strict);
    // Parallel fan-out hint survives.
    let py = poly
        .ir
        .stages
        .iter()
        .find(|s| s.id == "py-hot-reload")
        .expect("py stage");
    assert_eq!(py.concurrency, ConcurrencyIr::Parallel);
    assert_eq!(py.sandbox, SandboxIr::Build);
}

#[test]
fn golden_json_pins_contract_key_order_and_tag_first_enums() {
    let root = repo_root();
    let text = fs::read_to_string(root.join("specs/generated/pipelines/spawn-rust.ir.json"))
        .expect("read rust golden");

    assert_key_order(
        &text,
        &[
            "\"schema_version\"",
            "\"name\"",
            "\"version\"",
            "\"trust_floor\"",
            "\"plugins\"",
            "\"policies\"",
            "\"stages\"",
            "\"topo_order\"",
        ],
    );

    // First stage object: the exact StageIr field order from the contract.
    let stage_marker = "\"id\": \"rust-static-audit\"";
    let stage_start = text.find(stage_marker).expect("first stage id");
    let next_stage_marker = "\"id\": \"rust-build\"";
    let search_from = stage_start + stage_marker.len();
    let stage_end = text[search_from..]
        .find(next_stage_marker)
        .map_or(text.len(), |offset| search_from + offset);
    let stage_slice = &text[stage_start..stage_end];
    assert_key_order(
        stage_slice,
        &[
            "\"id\"",
            "\"kind\"",
            "\"depends_on\"",
            "\"when_changed\"",
            "\"sandbox\"",
            "\"timeout_s\"",
            "\"concurrency\"",
            "\"cache_inputs\"",
            "\"env\"",
            "\"action\"",
            "\"policy\"",
        ],
    );

    // Internally-tagged action: `kind` is the first key of the action object.
    let action_at = stage_slice.find("\"action\"").expect("action key");
    let action_block = &stage_slice[action_at..];
    let tag_at = action_block.find("\"kind\"").expect("action tag");
    let plugin_at = action_block.find("\"plugin\"").expect("plugin field");
    assert!(tag_at < plugin_at);
    assert!(action_block.contains("\"kind\": \"plugin\""));

    // Internally-tagged combinator in the named test policy chain.
    let policy_at = text
        .find("\"rust_test_policy\"")
        .expect("test policy map key");
    let policy_block = &text[policy_at..];
    let tag_at = policy_block
        .find("\"kind\": \"pass_k_of_n\"")
        .expect("combinator tag");
    let k_at = policy_block.find("\"k\"").expect("k field");
    assert!(tag_at < k_at);
}

#[test]
fn ir_round_trips_through_serde_and_matches_committed_goldens() {
    let root = repo_root();
    for stem in ["spawn-rust", "web-frontend", "polyglot-service"] {
        let src = fs::read_to_string(root.join(format!("specs/pipelines/{stem}.pipeline")))
            .expect("read spec");
        let bundle = compile_pipeline(&src).expect("compile spec");

        let compact = serde_json::to_string(&bundle.ir).expect("serialize IR");
        let back: GatePipelineIr = serde_json::from_str(&compact).expect("deserialize IR");
        assert_eq!(back, bundle.ir, "IR serde round-trip changed {stem}");

        let committed =
            fs::read_to_string(root.join(format!("specs/generated/pipelines/{stem}.ir.json")))
                .expect("read golden");
        let from_golden: GatePipelineIr =
            serde_json::from_str(&committed).expect("golden must deserialize as GatePipelineIr");
        assert_eq!(
            from_golden, bundle.ir,
            "golden IR != compiled IR for {stem}"
        );
    }
}

#[test]
fn compilation_is_deterministic_across_runs() {
    let src = fs::read_to_string(repo_root().join("specs/pipelines/polyglot-service.pipeline"))
        .expect("read polyglot spec");

    let first = compile_pipeline(&src).expect("first compile");
    let second = compile_pipeline(&src).expect("second compile");
    assert_eq!(first.ir_json, second.ir_json);
    assert_eq!(first.ir, second.ir);

    let rendered = render_pipeline_json(&first.ir).expect("render");
    assert_eq!(rendered, first.ir_json);
}

#[test]
fn spec_referenced_entrypoints_exist_and_plugin_fixtures_are_executable() {
    let root = repo_root();
    for rel in [
        "rsi/scenarios/check-clippy.sh",
        "rsi/scenarios/check-web.sh",
        "rsi/scenarios/check-tests.sh",
        "specs/gates/040-queue-core.gate",
        "specs/pipelines/plugins/py-hot-reload.sh",
        "specs/pipelines/plugins/go-hot-reload.sh",
        "specs/pipelines/plugins/rust-hot-reload.sh",
    ] {
        assert!(
            root.join(rel).is_file(),
            "spec references missing entrypoint `{rel}`"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for rel in [
            "specs/pipelines/plugins/py-hot-reload.sh",
            "specs/pipelines/plugins/go-hot-reload.sh",
            "specs/pipelines/plugins/rust-hot-reload.sh",
        ] {
            let mode = fs::metadata(root.join(rel))
                .expect("metadata")
                .permissions()
                .mode();
            assert!(
                mode & 0o111 != 0,
                "`{rel}` must be executable (mode {mode:o})"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Grammar and lowering
// ---------------------------------------------------------------------------

#[test]
fn minimal_pipeline_applies_sandbox_and_concurrency_defaults() {
    let src = doc("", &builtin_stage("only"));
    let bundle = compile_pipeline(&src).expect("minimal pipeline compiles");
    let ir = &bundle.ir;

    assert_eq!(ir.topo_order, vec!["only"]);
    assert!(ir.policies.is_empty());
    assert!(ir.plugins.is_empty());

    let stage = ir.stages.first().expect("one stage");
    assert_eq!(stage.id, "only");
    assert_eq!(stage.kind, StageKindIr::Build);
    assert_eq!(stage.sandbox, SandboxIr::Strict); // inherited from floor
    assert_eq!(stage.concurrency, ConcurrencyIr::Serial); // default
    assert!(stage.policy.is_empty());
    assert!(stage.env.is_empty());
    assert!(stage.depends_on.is_empty());
    assert_eq!(
        stage.action,
        ActionIr::Builtin {
            name: "ok".to_string()
        }
    );
}

#[test]
fn call_actions_accept_comma_separated_adjacent_and_trailing_comma_args() {
    let src = r#"
pipeline "args" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 600;
    }
    plugin "tool" {
        kind = "executable";
        entrypoint = "bin/tool";
        capabilities = ["watch"];
    }
    stage "comma-command" {
        kind = "build";
        timeout_s = 10;
        action = command("cargo", "test", "--test-threads=1",);
    }
    stage "adjacent-plugin" {
        kind = "scenario";
        timeout_s = 10;
        action = plugin("tool" "--watch" "services/x");
    }
    stage "trailing-plugin" {
        kind = "scenario";
        timeout_s = 10;
        action = plugin("tool", "--once",);
    }
}
"#;
    let bundle = compile_pipeline(src).expect("mixed call argument styles compile");
    let stages = &bundle.ir.stages;

    let comma = stages
        .iter()
        .find(|s| s.id == "comma-command")
        .expect("comma stage");
    assert_eq!(
        comma.action,
        ActionIr::Command {
            argv: vec![
                "cargo".to_string(),
                "test".to_string(),
                "--test-threads=1".to_string()
            ]
        }
    );

    let adjacent = stages
        .iter()
        .find(|s| s.id == "adjacent-plugin")
        .expect("adjacent stage");
    assert_eq!(
        adjacent.action,
        ActionIr::Plugin {
            plugin: "tool".to_string(),
            args: vec!["--watch".to_string(), "services/x".to_string()]
        }
    );

    let trailing = stages
        .iter()
        .find(|s| s.id == "trailing-plugin")
        .expect("trailing stage");
    assert_eq!(
        trailing.action,
        ActionIr::Plugin {
            plugin: "tool".to_string(),
            args: vec!["--once".to_string()]
        }
    );
}

#[test]
fn every_combinator_and_metric_operator_lowers_in_chain_order() {
    let src = doc(
        r#"policy all_kinds = pass(2 of 3) + red_before_green + retry_on_flake(2)
            + metric_guard "ratio_up" <= baseline * 1.5
            + metric_guard "ratio_down" >= baseline * 0.5
            + metric_guard "abs_upper" <= 10
            + metric_guard "abs_lower" >= 0.25
            + quorum(2 of ["s1", "s2"]);"#,
        &format!(
            "{}\n{}",
            builtin_stage("s1"),
            builtin_stage("s2").replace("\"s1\"", "\"s2\"")
        ),
    );
    let bundle = compile_pipeline(&src).expect("full combinator chain compiles");
    let chain = &bundle.ir.policies["all_kinds"];
    // Source chain order: pass, red_before_green, retry, four metric guards,
    // quorum -> eight combinators total.
    assert_eq!(chain.len(), 8);

    assert!(matches!(
        &chain[0],
        PolicyCombinatorIr::PassKOfN { k: 2, n: 3 }
    ));
    assert!(matches!(chain[1], PolicyCombinatorIr::RedBeforeGreen));
    assert!(matches!(
        chain[2],
        PolicyCombinatorIr::RetryOnFlake { max_retries: 2 }
    ));
    assert!(matches!(
        &chain[3],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::LeBaselineRatio, value, .. }
            if (*value - 1.5).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[4],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::GeBaselineRatio, value, .. }
            if (*value - 0.5).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[5],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::Le, value, .. }
            if (*value - 10.0).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[6],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::Ge, value, .. }
            if (*value - 0.25).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[7],
        PolicyCombinatorIr::Quorum { required: 2, stages }
            if stages.iter().map(String::as_str).collect::<Vec<_>>()
                == vec!["s1", "s2"]
    ));
}

#[test]
fn parse_check_and_compile_ir_steps_compose() {
    let src = doc("", &builtin_stage("solo"));
    let ast = parse_pipeline(&src).expect("parse");
    let topo = check_pipeline(&ast).expect("check");
    assert_eq!(topo, vec!["solo"]);
    let ir = compile_ir(&ast, &topo);
    let json = render_pipeline_json(&ir).expect("render");
    assert!(json.contains("\"topo_order\": [\n    \"solo\"\n  ]"));
}

// ---------------------------------------------------------------------------
// Fail-closed diagnostics
// ---------------------------------------------------------------------------

#[test]
fn cycle_is_reported_with_exact_chain_and_all_stage_ids() {
    let src = doc(
        "",
        r#"stage "cyc-a" {
        kind = "build"; timeout_s = 10; action = builtin("b");
        depends_on = ["cyc-c"];
    }
    stage "cyc-b" {
        kind = "build"; timeout_s = 10; action = builtin("b");
        depends_on = ["cyc-a"];
    }
    stage "cyc-c" {
        kind = "build"; timeout_s = 10; action = builtin("b");
        depends_on = ["cyc-b"];
    }"#,
    );
    let err = expect_compile_err(&src);
    assert!(
        err.message.contains("dependency cycle"),
        "expected cycle diagnostic, got: {}",
        err.message
    );
    for id in ["cyc-a", "cyc-b", "cyc-c"] {
        assert!(
            err.message.contains(id),
            "cycle message missing {id}: {}",
            err.message
        );
    }
    assert!(
        err.message.contains(" -> "),
        "cycle chain uses arrows: {}",
        err.message
    );
}

#[test]
fn unknown_references_are_rejected() {
    assert_rejected(
        &doc(
            "",
            &stage_with_action(r#"builtin("b")"#).replace(
                "action = builtin(\"b\");",
                "depends_on = [\"ghost\"];\n        action = builtin(\"b\");",
            ),
        ),
        "references unknown stage `ghost`",
    );

    let unknown_policy = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10; action = builtin("b");
        policy = ghost_policy;
    }"#,
    );
    assert_rejected(&unknown_policy, "references unknown policy `ghost_policy`");

    let unknown_plugin = doc("", &stage_with_action(r#"plugin("ghost-plugin")"#));
    assert_rejected(&unknown_plugin, "references unknown plugin `ghost-plugin`");

    let unknown_quorum = doc(
        r#"policy q = quorum(1 of ["ghost-stage"]);"#,
        &builtin_stage("s1"),
    );
    assert_rejected(
        &unknown_quorum,
        "quorum references unknown stage `ghost-stage`",
    );
}

#[test]
fn duplicate_ids_are_rejected() {
    let duplicate_stage = doc(
        "",
        &format!("{}\n{}", builtin_stage("dup"), builtin_stage("dup")),
    );
    assert_rejected(&duplicate_stage, "duplicate stage id `dup`");

    let duplicate_plugin = doc(
        r#"plugin "p" { kind = "executable"; entrypoint = "a.sh"; capabilities = ["c"]; }
           plugin "p" { kind = "executable"; entrypoint = "b.sh"; capabilities = ["c"]; }"#,
        &builtin_stage("s1"),
    );
    assert_rejected(&duplicate_plugin, "duplicate plugin name `p`");

    let duplicate_policy = doc(
        r"policy p = pass(1 of 1);
           policy p = pass(1 of 1);",
        &builtin_stage("s1"),
    );
    assert_rejected(&duplicate_policy, "duplicate policy name `p`");
}

#[test]
fn pass_and_quorum_bounds_are_enforced() {
    assert_rejected(
        &doc("policy p = pass(0 of 3);", &builtin_stage("s1")),
        "k >= 1",
    );
    assert_rejected(
        &doc("policy p = pass(5 of 3);", &builtin_stage("s1")),
        "k <= n",
    );
    assert_rejected(
        &doc("policy p = pass(1 of 0);", &builtin_stage("s1")),
        "n >= 1",
    );

    assert_rejected(
        &doc(r#"policy q = quorum(3 of ["s1"]);"#, &builtin_stage("s1")),
        "exceeds the number of referenced stages (1)",
    );
    assert_rejected(
        &doc(r#"policy q = quorum(0 of ["s1"]);"#, &builtin_stage("s1")),
        "required >= 1",
    );
    assert_rejected(
        &doc("policy q = quorum(1 of []);", &builtin_stage("s1")),
        "quorum(...) requires at least one referenced stage",
    );
}

#[test]
fn timeout_and_floor_bounds_are_enforced() {
    let zero_stage = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 0; action = builtin("b");
    }"#,
    );
    assert_rejected(&zero_stage, "stage `s1` timeout_s must be > 0");

    let zero_floor = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "strict";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 0;
    }
    stage "s1" { kind = "build"; timeout_s = 10; action = builtin("b"); }
}
"#;
    assert_rejected(zero_floor, "trust_floor.max_timeout_s must be > 0");

    let over_floor = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "strict";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 100;
    }
    stage "s1" { kind = "build"; timeout_s = 200; action = builtin("b"); }
}
"#;
    assert_rejected(over_floor, "exceeds trust_floor.max_timeout_s 100");
}

#[test]
fn sha256_must_be_64_hex_characters() {
    let bad_length = doc(
        r#"plugin "p" {
        kind = "executable"; entrypoint = "a.sh"; capabilities = ["c"];
        sha256 = "c4752128bc1086419fde550ca63841e0abec0dbe6b07231bcdb67a49af085ca";
    }"#,
        &builtin_stage("s1"),
    );
    assert_rejected(&bad_length, "exactly 64 hexadecimal characters");

    let non_hex = doc(
        r#"plugin "p" {
        kind = "executable"; entrypoint = "a.sh"; capabilities = ["c"];
        sha256 = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
    }"#,
        &builtin_stage("s1"),
    );
    assert_rejected(&non_hex, "exactly 64 hexadecimal characters");
}

#[test]
fn path_traversal_and_control_characters_are_rejected() {
    let scenario_traversal = doc("", &stage_with_action(r#"scenario("../etc/passwd")"#));
    assert_rejected(&scenario_traversal, "`..` path traversal");

    let plugin_traversal = doc(
        r#"plugin "p" { kind = "executable"; entrypoint = "../bin/x"; capabilities = ["c"]; }"#,
        &builtin_stage("s1"),
    );
    assert_rejected(&plugin_traversal, "`..` path traversal");

    let glob_traversal = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10;
        when_changed = ["../*"];
        action = builtin("b");
    }"#,
    );
    assert_rejected(&glob_traversal, "`..` path traversal");

    let bad_stage_id = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"]; min_sandbox = "strict";
        require_static_audit = false; forbid_empty_tests = true; max_timeout_s = 3600;
    }
    stage "../evil" { kind = "build"; timeout_s = 10; action = builtin("b"); }
}
"#;
    assert_rejected(bad_stage_id, "must start with an ASCII letter or digit");

    let bad_protected = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["../secret"];
        min_sandbox = "strict";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "s1" { kind = "build"; timeout_s = 10; action = builtin("b"); }
}
"#;
    assert_rejected(bad_protected, "`..` path traversal");

    // The DSL escape `\n` decodes to a real LF inside the env value, which
    // the hygiene check must reject.
    let control_env = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10;
        env FOO = "a\nb";
        action = builtin("b");
    }"#,
    );
    assert_rejected(&control_env, "control characters");
}

#[test]
fn trust_floor_sandbox_is_a_lower_bound() {
    let floor_strict_stage_none = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10; sandbox = "none";
        action = builtin("b");
    }"#,
    );
    assert_rejected(
        &floor_strict_stage_none,
        "sandbox `none` is weaker than trust_floor.min_sandbox `strict`",
    );

    let floor_strict_stage_build = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10; sandbox = "build";
        action = builtin("b");
    }"#,
    );
    assert_rejected(
        &floor_strict_stage_build,
        "sandbox `build` is weaker than trust_floor.min_sandbox `strict`",
    );

    // Omitting the stage sandbox inherits the floor and is accepted.
    let inherited = doc("", &builtin_stage("s1"));
    assert!(compile_pipeline(&inherited).is_ok());

    // A stronger stage sandbox than the floor is accepted.
    let stronger = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10; sandbox = "strict";
        action = builtin("b");
    }"#,
    );
    assert!(compile_pipeline(&stronger).is_ok());
}

#[test]
fn require_static_audit_flag_is_enforced() {
    let missing_audit = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = true;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "build-only" { kind = "build"; timeout_s = 10; action = builtin("b"); }
}
"#;
    assert_rejected(
        missing_audit,
        "require_static_audit = true requires at least one stage with `kind = \"static_audit\"`",
    );

    let with_audit = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = true;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "audit" { kind = "static_audit"; timeout_s = 10; action = builtin("a"); }
    stage "build" { kind = "build"; timeout_s = 10; depends_on = ["audit"]; action = builtin("b"); }
}
"#;
    let bundle = compile_pipeline(with_audit).expect("static audit stage satisfies floor");
    assert_eq!(bundle.ir.topo_order, vec!["audit", "build"]);
}

#[test]
fn header_and_grammar_errors_are_diagnosed() {
    let bad_version = r#"
pipeline "t" version 2 {
    trust_floor {
        protected_paths = ["crates/"]; min_sandbox = "strict";
        require_static_audit = false; forbid_empty_tests = true; max_timeout_s = 3600;
    }
    stage "s1" { kind = "build"; timeout_s = 10; action = builtin("b"); }
}
"#;
    assert_rejected(bad_version, "unsupported pipeline version `2`");

    let missing_floor = r#"
pipeline "t" version 1 {
    stage "s1" { kind = "build"; timeout_s = 10; action = builtin("b"); }
}
"#;
    assert_rejected(missing_floor, "pipeline must declare a `trust_floor");

    let unknown_decl = r#"
pipeline "t" version 1 {
    widget "gadget" { }
    trust_floor {
        protected_paths = ["crates/"]; min_sandbox = "strict";
        require_static_audit = false; forbid_empty_tests = true; max_timeout_s = 3600;
    }
}
"#;
    assert_rejected(unknown_decl, "unknown top-level declaration `widget`");

    let stray_char = "pipeline \"t\" version 1 { - }";
    assert_rejected(stray_char, "unexpected character `-`");
}

// ---------------------------------------------------------------------------
// AST-level teeth for values the grammar cannot spell
// ---------------------------------------------------------------------------

fn ast_with_metric(value: f64, op: MetricOp) -> PipelineAst {
    let zero = spawn_dsl::Span::default();
    PipelineAst {
        name: "ast-edge".to_string(),
        name_span: zero,
        version: 1,
        version_span: zero,
        span: zero,
        trust_floor: TrustFloorAst {
            span: zero,
            protected_paths: vec![spanned("crates/".to_string())],
            min_sandbox: SandboxLevel::Strict,
            require_static_audit: false,
            forbid_empty_tests: true,
            max_timeout_s: 3600,
            max_timeout_span: zero,
        },
        plugins: Vec::new(),
        policies: vec![PolicyDefAst {
            name: spanned("edge_policy".to_string()),
            combinators: vec![CombinatorAst::MetricGuard {
                metric: "m".to_string(),
                op,
                value,
                span: zero,
            }],
            span: zero,
        }],
        stages: vec![StageAst {
            id: spanned("s1".to_string()),
            span: zero,
            kind: StageKind::Build,
            kind_span: zero,
            depends_on: Vec::new(),
            when_changed: Vec::new(),
            sandbox: None,
            sandbox_span: None,
            timeout_s: 600,
            timeout_span: zero,
            concurrency: None,
            concurrency_span: None,
            cache_inputs: Vec::new(),
            env: Vec::new(),
            action: ActionAst::Builtin {
                name: spanned("b".to_string()),
                span: zero,
            },
            policy: Some(StagePolicyAst::Named(spanned("edge_policy".to_string()))),
        }],
    }
}

#[test]
fn metric_guard_rejects_nan_infinity_zero_and_negative_at_ast_level() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
        let ast = ast_with_metric(value, MetricOp::Le);
        let err = check_pipeline(&ast).expect_err("non-positive/non-finite metric must fail");
        assert!(
            err.message.contains("finite and strictly positive"),
            "value `{value}` should be rejected by the metric bound: {}",
            err.message
        );
    }

    let ast = ast_with_metric(0.95, MetricOp::Ge);
    let topo = check_pipeline(&ast).expect("a finite positive metric passes");
    assert_eq!(topo, vec!["s1"]);
    let ir = compile_ir(&ast, &topo);
    assert_eq!(ir.policies["edge_policy"].len(), 1);
}

// ---------------------------------------------------------------------------
// CLI contract
// ---------------------------------------------------------------------------

#[test]
fn cli_compile_check_and_drift_contract() {
    let sandbox = CliSandbox::new();
    let src = r#"
pipeline "cli-mini" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 600;
    }
    stage "only" { kind = "build"; timeout_s = 30; action = builtin("ok"); }
}
"#;
    let spec = sandbox.write("mini.pipeline", src);
    let out = sandbox.path("out");
    let spec_s = spec.display().to_string();
    let out_s = out.display().to_string();

    let compile = run_cli(&[
        "pipeline",
        "compile",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert!(
        compile.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let artifact = out.join("mini.ir.json");
    let on_disk = fs::read_to_string(&artifact).expect("artifact written");
    let expected = compile_pipeline(src).expect("library compile").ir_json;
    assert_eq!(on_disk, expected, "CLI artifact must equal library JSON");

    let check = run_cli(&[
        "pipeline",
        "check",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert!(
        check.status.success(),
        "check on fresh output failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    // Corrupt the artifact -> check fails closed with exit 1 and a drift line.
    fs::write(&artifact, "{}\n").expect("corrupt artifact");
    let drift = run_cli(&[
        "pipeline",
        "check",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert_eq!(drift.status.code(), Some(1));
    let drift_err = String::from_utf8_lossy(&drift.stderr);
    assert!(drift_err.contains("drift"), "stderr: {drift_err}");

    // Delete the artifact -> missing artifact is also drift (fail closed).
    fs::remove_file(&artifact).expect("remove artifact");
    let missing = run_cli(&[
        "pipeline",
        "check",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("drift"),
        "missing artifact must report drift"
    );

    // Recompile restores the artifact and check is green again.
    let recompile = run_cli(&[
        "pipeline",
        "compile",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert!(recompile.status.success());
    let recheck = run_cli(&[
        "pipeline",
        "check",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert!(recheck.status.success());
}

#[test]
fn cli_compile_failure_exits_1_and_usage_errors_exit_2() {
    let sandbox = CliSandbox::new();
    let bad = sandbox.write(
        "bad.pipeline",
        r#"
pipeline "bad" version 1 {
    trust_floor {
        protected_paths = ["crates/"]; min_sandbox = "strict";
        require_static_audit = false; forbid_empty_tests = true; max_timeout_s = 10;
    }
    stage "a" {
        kind = "build"; timeout_s = 1; action = builtin("b");
        depends_on = ["nope"];
    }
}
"#,
    );
    let out = sandbox.path("out");
    let bad_s = bad.display().to_string();
    let out_s = out.display().to_string();

    let compile_bad = run_cli(&[
        "pipeline",
        "compile",
        bad_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert_eq!(compile_bad.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&compile_bad.stderr);
    assert!(stderr.contains("compile error"), "stderr: {stderr}");
    assert!(stderr.contains("unknown stage `nope`"), "stderr: {stderr}");

    // `check` on an uncompilable spec also exits 1 (it compiles before compare).
    let check_bad = run_cli(&[
        "pipeline",
        "check",
        bad_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert_eq!(check_bad.status.code(), Some(1));

    let missing_args = run_cli(&["pipeline", "compile"]);
    assert_eq!(missing_args.status.code(), Some(2));

    let unknown_subcommand = run_cli(&["frobnicate"]);
    assert_eq!(unknown_subcommand.status.code(), Some(2));

    let help = run_cli(&["--help"]);
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("pipeline compile <spec.pipeline>"));
    assert!(stdout.contains("pipeline check <spec.pipeline>"));
}

#[test]
fn cli_checks_every_committed_golden_with_zero_drift() {
    let root = repo_root();
    let gen_dir = root.join("specs/generated/pipelines");
    let gen_s = gen_dir.display().to_string();
    for stem in ["spawn-rust", "web-frontend", "polyglot-service"] {
        let spec = root.join(format!("specs/pipelines/{stem}.pipeline"));
        let spec_s = spec.display().to_string();
        let result = run_cli(&[
            "pipeline",
            "check",
            spec_s.as_str(),
            "--out-dir",
            gen_s.as_str(),
        ]);
        assert!(
            result.status.success(),
            "CLI pipeline check for {stem} failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}
