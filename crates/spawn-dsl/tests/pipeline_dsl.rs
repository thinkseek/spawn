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
        // Round 2: the empty-tests structural requirement is enforced by
        // dedicated fixtures below; the shared build-only `doc()` stages
        // exercise the rest of the contract.
        forbid_empty_tests = false;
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
            "rust-clippy",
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
            "rust-clippy",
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
    // Round 2 floor audit stage: a real `static_audit` builtin with an empty
    // trigger list and no environment.
    let audit = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-static-audit")
        .expect("audit stage");
    assert_eq!(audit.kind, StageKindIr::StaticAudit);
    assert_eq!(
        audit.action,
        ActionIr::Builtin {
            name: "static_audit".to_string()
        }
    );
    assert!(audit.when_changed.is_empty());
    assert!(audit.env.is_empty());
    assert!(audit.depends_on.is_empty());
    assert!(matches!(
        audit.policy.as_slice(),
        [PolicyCombinatorIr::PassKOfN { k: 1, n: 1 }]
    ));
    // The clippy stage carries the toolchain environment (BTreeMap order).
    let clippy_stage = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-clippy")
        .expect("clippy stage");
    assert_eq!(
        clippy_stage
            .env
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["CARGO_TARGET_DIR", "RUSTUP_TOOLCHAIN"]
    );
    assert_eq!(
        clippy_stage.action,
        ActionIr::Plugin {
            plugin: "rust-clippy-runner".to_string(),
            args: vec!["--workspace".to_string(), "--all-targets".to_string()]
        }
    );
    assert_eq!(
        clippy_stage.depends_on,
        vec!["rust-static-audit".to_string()]
    );
    // Named policy chains are flattened into the referencing stage. Round 2
    // keeps exactly one attempt-driver per chain: pass(3 of 3) plus the
    // non-driving test-count metric guard (the old retry driver moved out).
    let tests = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-cargo-tests")
        .expect("tests stage");
    assert_eq!(tests.policy.len(), 2);
    assert!(matches!(
        tests.policy[0],
        PolicyCombinatorIr::PassKOfN { k: 3, n: 3 }
    ));
    assert!(matches!(
        &tests.policy[1],
        PolicyCombinatorIr::MetricGuard {
            metric,
            op: MetricOpIr::GeBaselineRatio,
            value
        } if metric == "rust_test_count" && (*value - 0.98).abs() < 1e-12
    ));
    // The red-green stage keeps its sole red_before_green driver.
    let red_green = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-red-green")
        .expect("red-green stage");
    assert!(matches!(
        red_green.policy.as_slice(),
        [PolicyCombinatorIr::RedBeforeGreen]
    ));
    assert_eq!(
        red_green.action,
        ActionIr::Scenario {
            path: "rsi/scenarios/check-tests.sh".to_string()
        }
    );
    // Round 3: the latency bench stage is driven by the pinned POSIX plugin
    // `rust-latency-bench-probe` (the script runs the locked offline
    // `cargo bench --workspace --no-run` compile probe and emits
    // `METRIC p99_ms <positive-ms>`); the p99 baseline-ratio guard is kept.
    let bench = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-latency-bench")
        .expect("bench stage");
    assert_eq!(
        bench.action,
        ActionIr::Plugin {
            plugin: "rust-latency-bench-probe".to_string(),
            args: vec![]
        }
    );
    assert!(matches!(
        bench.policy[0],
        PolicyCombinatorIr::MetricGuard {
            metric: ref m,
            op: MetricOpIr::LeBaselineRatio,
            value
        } if m == "p99_ms" && (value - 1.10).abs() < 1e-12
    ));
    let latency_plugin = rust
        .ir
        .plugins
        .iter()
        .find(|p| p.name == "rust-latency-bench-probe")
        .expect("latency bench plugin");
    assert_eq!(latency_plugin.kind, PluginKindIr::Executable);
    assert_eq!(
        latency_plugin.entrypoint,
        "specs/pipelines/plugins/rust-latency-bench.sh"
    );
    assert_eq!(
        latency_plugin.capabilities,
        vec![
            "cargo".to_string(),
            "bench".to_string(),
            "metric".to_string()
        ]
    );
    assert_eq!(
        latency_plugin.sha256.as_deref(),
        Some("2cf64c5a33e00e6c627d6966fef0985d43147678ab06c915782d671329dfb727")
    );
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
    // Round 2 P1-5: the queue GateSpec plugin pins the GENERATED POSIX entry
    // point with its real on-disk sha256 (not the .gate source).
    let queue_plugin = rust
        .ir
        .plugins
        .iter()
        .find(|p| p.name == "rust-queue-gate-spec")
        .expect("queue gate-spec plugin");
    assert_eq!(queue_plugin.kind, PluginKindIr::GateSpec);
    assert_eq!(
        queue_plugin.entrypoint,
        "specs/generated/gates/040-queue-core.sh"
    );
    assert_eq!(
        queue_plugin.sha256.as_deref(),
        Some("9b216e59aafb7bc9e58ccd8fd345c13120c431ae76ac97028759d3f7fb9f4e3d")
    );
    let queue_stage = rust
        .ir
        .stages
        .iter()
        .find(|s| s.id == "rust-queue-core")
        .expect("queue stage");
    assert_eq!(
        queue_stage.action,
        ActionIr::Plugin {
            plugin: "rust-queue-gate-spec".to_string(),
            args: vec!["--queue".to_string(), "core".to_string()]
        }
    );

    let web = load("web-frontend");
    assert_eq!(
        web.ir.topo_order,
        vec![
            "web-static-audit",
            "web-typecheck",
            "web-build-bundle",
            "web-unit-tests",
            "web-toolchain-gate",
            "web-bundle-size-judge"
        ]
    );
    // Round 2: the web floor audit is a genuine unconditional builtin stage.
    let web_audit = web
        .ir
        .stages
        .iter()
        .find(|s| s.id == "web-static-audit")
        .expect("web static audit stage");
    assert_eq!(web_audit.kind, StageKindIr::StaticAudit);
    assert_eq!(
        web_audit.action,
        ActionIr::Builtin {
            name: "static_audit".to_string()
        }
    );
    assert!(web_audit.when_changed.is_empty());
    let web_typecheck = web
        .ir
        .stages
        .iter()
        .find(|s| s.id == "web-typecheck")
        .expect("web typecheck stage");
    assert_eq!(
        web_typecheck.depends_on,
        vec!["web-static-audit".to_string()]
    );
    // The sole retry driver in the web golden is retry_on_flake(1); the old
    // chain carried no other driver, and the audit/typecheck chains are
    // single pass(1 of 1) drivers.
    let web_tests = web
        .ir
        .stages
        .iter()
        .find(|s| s.id == "web-unit-tests")
        .expect("web unit tests stage");
    assert!(matches!(
        web_tests.policy.as_slice(),
        [PolicyCombinatorIr::RetryOnFlake { max_retries: 1 }]
    ));
    let judge = web
        .ir
        .plugins
        .iter()
        .find(|p| p.name == "web-bundle-judge")
        .expect("bundle judge plugin");
    assert_eq!(judge.kind, PluginKindIr::HttpJudge);
    assert_eq!(
        judge.entrypoint,
        "https://judge.spawn.internal/v1/bundle-size"
    );
    assert!(
        judge.sha256.is_none(),
        "http_judge must not carry a sha256 pin (got {:?})",
        judge.sha256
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
    // Round 2 P1-4: the poly quorum judge is an internal HTTPS DNS endpoint
    // (SSRF-safe host) with no sha256 pin.
    let poly_judge_plugin = poly
        .ir
        .plugins
        .iter()
        .find(|p| p.name == "poly-quorum-judge")
        .expect("poly quorum judge plugin");
    assert_eq!(poly_judge_plugin.kind, PluginKindIr::HttpJudge);
    assert_eq!(
        poly_judge_plugin.entrypoint,
        "https://judge.spawn.internal/v1/polyglot-quorum"
    );
    assert!(poly_judge_plugin.sha256.is_none());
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
    // Round 2 the first rust stage is the floor `static_audit` builtin; the
    // clippy scenario stage follows it.
    let stage_marker = "\"id\": \"rust-static-audit\"";
    let stage_start = text.find(stage_marker).expect("first stage id");
    let next_stage_marker = "\"id\": \"rust-clippy\"";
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

    // Internally-tagged builtin action: `kind` is the first key of the
    // action object and the audit lowers to `builtin("static_audit")`.
    let action_at = stage_slice.find("\"action\"").expect("action key");
    let action_block = &stage_slice[action_at..];
    let tag_at = action_block.find("\"kind\"").expect("action tag");
    let name_at = action_block.find("\"name\"").expect("builtin name field");
    assert!(tag_at < name_at);
    assert!(action_block.contains("\"kind\": \"builtin\""));
    assert!(action_block.contains("\"name\": \"static_audit\""));

    // The clippy stage carries the internally-tagged plugin action; its tag
    // must precede the `plugin` name field.
    let clippy_marker = "\"id\": \"rust-clippy\"";
    let clippy_start = text.find(clippy_marker).expect("clippy stage id");
    let build_marker = "\"id\": \"rust-build\"";
    let clippy_search = clippy_start + clippy_marker.len();
    let clippy_end = text[clippy_search..]
        .find(build_marker)
        .map_or(text.len(), |offset| clippy_search + offset);
    let clippy_slice = &text[clippy_start..clippy_end];
    let clippy_action_at = clippy_slice.find("\"action\"").expect("clippy action");
    let clippy_action = &clippy_slice[clippy_action_at..];
    let clippy_tag = clippy_action.find("\"kind\"").expect("plugin action tag");
    let plugin_field = clippy_action.find("\"plugin\"").expect("plugin field");
    assert!(clippy_tag < plugin_field);
    assert!(clippy_action.contains("\"kind\": \"plugin\""));
    assert!(clippy_action.contains("\"plugin\": \"rust-clippy-runner\""));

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
        "specs/generated/gates/040-queue-core.sh",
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
            "specs/generated/gates/040-queue-core.sh",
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
    // Round 2 contract: a chain may carry at most ONE attempt-driver. The
    // mixed chain below keeps `pass(2 of 3)` as its sole driver and covers
    // all four metric operators plus a topology-valid quorum anchored by a
    // stage that depends on every quorum member. `red_before_green` and
    // `retry_on_flake` each get their own single-driver policy so their
    // lowering/order coverage is preserved.
    let src = doc(
        r#"policy chain_all = pass(2 of 3)
            + metric_guard "ratio_up" <= baseline * 1.5
            + metric_guard "ratio_down" >= baseline * 0.5
            + metric_guard "abs_upper" <= 10
            + metric_guard "abs_lower" >= 0.25
            + quorum(2 of ["q-member-a", "q-member-b"]);
           policy red_only = red_before_green;
           policy retry_only = retry_on_flake(2);"#,
        r#"stage "q-member-a" {
            kind = "build"; timeout_s = 10; action = builtin("ok");
        }
        stage "q-member-b" {
            kind = "build"; timeout_s = 10; action = builtin("ok");
        }
        stage "q-anchor" {
            kind = "judge"; timeout_s = 10;
            depends_on = ["q-member-a", "q-member-b"];
            action = builtin("ok");
            policy = chain_all;
        }"#,
    );
    let bundle = compile_pipeline(&src).expect("single-driver mixed chain compiles");
    let chain = &bundle.ir.policies["chain_all"];
    // Source chain order: pass, four metric guards, quorum -> six nodes.
    assert_eq!(chain.len(), 6);

    assert!(matches!(
        &chain[0],
        PolicyCombinatorIr::PassKOfN { k: 2, n: 3 }
    ));
    assert!(matches!(
        &chain[1],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::LeBaselineRatio, value, .. }
            if (*value - 1.5).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[2],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::GeBaselineRatio, value, .. }
            if (*value - 0.5).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[3],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::Le, value, .. }
            if (*value - 10.0).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[4],
        PolicyCombinatorIr::MetricGuard { op: MetricOpIr::Ge, value, .. }
            if (*value - 0.25).abs() < 1e-12
    ));
    assert!(matches!(
        &chain[5],
        PolicyCombinatorIr::Quorum { required: 2, stages }
            if stages.iter().map(String::as_str).collect::<Vec<_>>()
                == vec!["q-member-a", "q-member-b"]
    ));
    assert!(matches!(
        bundle.ir.policies["red_only"].as_slice(),
        [PolicyCombinatorIr::RedBeforeGreen]
    ));
    assert!(matches!(
        bundle.ir.policies["retry_only"].as_slice(),
        [PolicyCombinatorIr::RetryOnFlake { max_retries: 2 }]
    ));
    // The anchor stage flattens the same chain into its policy.
    let anchor = bundle
        .ir
        .stages
        .iter()
        .find(|s| s.id == "q-anchor")
        .expect("quorum anchor");
    assert_eq!(anchor.policy.len(), 6);
    assert_eq!(
        bundle.ir.topo_order,
        vec!["q-member-a", "q-member-b", "q-anchor"]
    );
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
        kind = "build"; timeout_s = 10; action = builtin("ok");
        depends_on = ["cyc-c"];
    }
    stage "cyc-b" {
        kind = "build"; timeout_s = 10; action = builtin("ok");
        depends_on = ["cyc-a"];
    }
    stage "cyc-c" {
        kind = "build"; timeout_s = 10; action = builtin("ok");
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
            &stage_with_action(r#"builtin("ok")"#).replace(
                "action = builtin(\"ok\");",
                "depends_on = [\"ghost\"];\n        action = builtin(\"ok\");",
            ),
        ),
        "references unknown stage `ghost`",
    );

    let unknown_policy = doc(
        "",
        r#"stage "s1" {
        kind = "build"; timeout_s = 10; action = builtin("ok");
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
        action = builtin("ok");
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
    stage "build-only" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
}
"#;
    assert_rejected(
        missing_audit,
        "require_static_audit = true requires a stage with",
    );

    // A conforming audit stage plus a downstream build and a verification
    // scenario satisfies BOTH floor flags.
    let with_audit = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = true;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "audit" {
        kind = "static_audit"; timeout_s = 10;
        action = builtin("static_audit");
    }
    stage "build" {
        kind = "build"; timeout_s = 10; depends_on = ["audit"];
        action = builtin("ok");
    }
    stage "tests" {
        kind = "scenario"; timeout_s = 10; depends_on = ["build"];
        action = builtin("ok");
    }
}
"#;
    let bundle = compile_pipeline(with_audit).expect("conforming audit + tests satisfy floor");
    assert_eq!(bundle.ir.topo_order, vec!["audit", "build", "tests"]);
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
            // Build-only AST fixture: the empty-tests structural rule has its
            // own dedicated source-level tests below.
            forbid_empty_tests: false,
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
                name: spanned("ok".to_string()),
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
        forbid_empty_tests = false;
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

// ---------------------------------------------------------------------------
// Round 2 regression matrix (Codex R1 P1/P2 closure + Track 4B IR v1 parity)
// ---------------------------------------------------------------------------

/// Build an `http_judge` plugin document with the given endpoint and an
/// optional extra plugin body line (used for the sha256 rejection case).
fn http_judge_pipeline(url: &str, extra_line: &str) -> String {
    let plugin = format!(
        "plugin \"judge\" {{\n        kind = \"http_judge\";\n        entrypoint = \"{url}\";\n        capabilities = [\"judge\"];\n        {extra_line}\n    }}"
    );
    doc(&plugin, &builtin_stage("s1"))
}

/// Join `count` metric-guard combinators with ` + ` (each a valid finite,
/// positive absolute guard).
fn metric_chain(count: usize) -> String {
    let guard = r#"metric_guard "m" <= 1"#;
    let mut out = String::new();
    for i in 0..count {
        if i > 0 {
            out.push_str(" + ");
        }
        out.push_str(guard);
    }
    out
}

/// A pipeline document whose floor requires a conforming static audit but does
/// not also require verification stages (so audit-shape defects are isolated).
fn audit_floor_pipeline(stages: &str) -> String {
    r#"pipeline "audit-shape" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = true;
        forbid_empty_tests = false;
        max_timeout_s = 3600;
    }
    __STAGES__
}
"#
    .replace("__STAGES__", stages)
}

#[test]
fn r2_at_most_one_attempt_driver_per_chain() {
    // The exact old #476 rust_test_policy shape that the Track 4B R1
    // acceptance rejected: pass(k of n) plus retry_on_flake in one chain.
    assert_rejected(
        &doc(
            r"policy p = pass(3 of 3) + retry_on_flake(1);",
            &builtin_stage("s1"),
        ),
        "may contain at most one",
    );
    // The exact old red-green shape: red_before_green plus pass.
    assert_rejected(
        &doc(
            r"policy p = red_before_green + pass(1 of 1);",
            &builtin_stage("s1"),
        ),
        "may contain at most one",
    );
    // Three drivers in one named chain.
    assert_rejected(
        &doc(
            r"policy p = pass(1 of 1) + red_before_green + retry_on_flake(1);",
            &builtin_stage("s1"),
        ),
        "may contain at most one",
    );
    // The same rule applies to inline stage chains.
    let inline_two_drivers = doc(
        "",
        r#"stage "s1" {
            kind = "scenario"; timeout_s = 10;
            action = builtin("ok");
            policy = pass(1 of 1) + retry_on_flake(1);
        }"#,
    );
    assert_rejected(&inline_two_drivers, "may contain at most one");

    // A single driver (here retry) in an inline chain is accepted.
    let inline_one_driver = doc(
        "",
        r#"stage "s1" {
            kind = "scenario"; timeout_s = 10;
            action = builtin("ok");
            policy = retry_on_flake(1);
        }"#,
    );
    compile_pipeline(&inline_one_driver).expect("single inline driver compiles");
}

#[test]
fn r2_pass_and_retry_bounds_match_track4b_kernel() {
    assert_rejected(
        &doc("policy p = pass(17 of 17);", &builtin_stage("s1")),
        "MAX_PASS_N = 16",
    );
    assert_rejected(
        &doc("policy p = pass(1 of 17);", &builtin_stage("s1")),
        "MAX_PASS_N = 16",
    );
    assert_rejected(
        &doc("policy p = retry_on_flake(0);", &builtin_stage("s1")),
        "max_retries >= 1",
    );
    assert_rejected(
        &doc("policy p = retry_on_flake(17);", &builtin_stage("s1")),
        "MAX_RETRY_ATTEMPTS = 16",
    );

    for chain in [
        "policy p = pass(16 of 16);",
        "policy p = pass(1 of 16);",
        "policy p = retry_on_flake(16);",
    ] {
        let src = doc(chain, &builtin_stage("s1"));
        let result = compile_pipeline(&src);
        assert!(
            result.is_ok(),
            "boundary chain `{chain}` must compile: {result:?}"
        );
    }
}

#[test]
fn r2_identifier_rule_is_unified_across_all_named_entities() {
    // Leading underscore is rejected for every named entity (the lexer still
    // tokenizes it; the checker owns the aligned rule).
    let pipeline_leading_underscore = format!(
        "pipeline \"_bad\" version 1 {{\n{FLOOR_STRICT}\n{}\n}}\n",
        builtin_stage("s1")
    );
    assert_rejected(
        &pipeline_leading_underscore,
        "must start with an ASCII letter or digit",
    );

    assert_rejected(
        &doc(
            "",
            r#"stage "_s" { kind = "build"; timeout_s = 10; action = builtin("ok"); }"#,
        ),
        "must start with an ASCII letter or digit",
    );
    assert_rejected(
        &doc(r"policy _p = pass(1 of 1);", &builtin_stage("s1")),
        "must start with an ASCII letter or digit",
    );
    assert_rejected(
        &doc(
            r#"plugin "_p" { kind = "executable"; entrypoint = "a.sh"; capabilities = ["c"]; }"#,
            &builtin_stage("s1"),
        ),
        "must start with an ASCII letter or digit",
    );
    assert_rejected(
        &doc(
            r#"policy p = metric_guard "_m" <= 1;"#,
            &builtin_stage("s1"),
        ),
        "must start with an ASCII letter or digit",
    );

    // A dot is not in the aligned identifier alphabet.
    assert_rejected(
        &doc(
            "",
            r#"stage "a.b" { kind = "build"; timeout_s = 10; action = builtin("ok"); }"#,
        ),
        "may only contain ASCII letters, digits, `_`, and `-`",
    );

    // 65 bytes exceeds the 64-byte limit; exactly 64 is accepted.
    let too_long = "a".repeat(65);
    let long_src = doc(
        "",
        &format!(
            "stage \"{too_long}\" {{ kind = \"build\"; timeout_s = 10; action = builtin(\"ok\"); }}"
        ),
    );
    assert_rejected(&long_src, "64-byte identifier limit");

    let exactly_long = "a".repeat(64);
    let ok_src = doc(
        "",
        &format!(
            "stage \"{exactly_long}\" {{ kind = \"build\"; timeout_s = 10; action = builtin(\"ok\"); }}"
        ),
    );
    let bundle = compile_pipeline(&ok_src).expect("64-byte identifier is at the limit");
    assert_eq!(bundle.ir.topo_order, vec![exactly_long.as_str()]);
}

#[test]
fn r2_absolute_paths_and_negation_are_rejected_in_all_path_fields() {
    let abs_protected = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["/etc/passwd"];
        min_sandbox = "strict";
        require_static_audit = false;
        forbid_empty_tests = false;
        max_timeout_s = 3600;
    }
    stage "s1" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
}
"#;
    assert_rejected(abs_protected, "absolute paths (leading `/`)");

    let negated_protected = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["!crates/"];
        min_sandbox = "strict";
        require_static_audit = false;
        forbid_empty_tests = false;
        max_timeout_s = 3600;
    }
    stage "s1" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
}
"#;
    assert_rejected(negated_protected, "must not start with `!`");

    let abs_when_changed = doc(
        "",
        r#"stage "s1" {
            kind = "build"; timeout_s = 10;
            when_changed = ["/etc/passwd"];
            action = builtin("ok");
        }"#,
    );
    assert_rejected(&abs_when_changed, "absolute paths (leading `/`)");

    let abs_cache = doc(
        "",
        r#"stage "s1" {
            kind = "build"; timeout_s = 10;
            cache_inputs = ["/etc/passwd"];
            action = builtin("ok");
        }"#,
    );
    assert_rejected(&abs_cache, "absolute paths (leading `/`)");

    let abs_plugin_exec = doc(
        r#"plugin "p" { kind = "executable"; entrypoint = "/bin/x"; capabilities = ["c"]; }"#,
        &builtin_stage("s1"),
    );
    assert_rejected(&abs_plugin_exec, "absolute paths (leading `/`)");

    let abs_plugin_gate_spec = doc(
        r#"plugin "p" { kind = "gate_spec"; entrypoint = "/specs/gates/x.gate"; capabilities = ["c"]; }"#,
        &builtin_stage("s1"),
    );
    assert_rejected(&abs_plugin_gate_spec, "absolute paths (leading `/`)");

    let abs_scenario = doc("", &stage_with_action(r#"scenario("/etc/passwd")"#));
    assert_rejected(&abs_scenario, "absolute paths (leading `/`)");
}

#[test]
fn r2_http_judge_rejects_sha256_pin() {
    let src = http_judge_pipeline(
        "https://judge.spawn.internal/v1/bundle-size",
        r#"sha256 = "9b216e59aafb7bc9e58ccd8fd345c13120c431ae76ac97028759d3f7fb9f4e3d";"#,
    );
    assert_rejected(&src, "must not declare `sha256`");
}

#[test]
fn r2_http_judge_ssrf_blocklist_is_fail_closed() {
    // Canonical special-range literals are classified against the SSRF
    // blocklist and rejected with the SSRF contract diagnostic.
    let blocked_canonical = [
        "http://127.0.0.1:18091/x",
        "http://localhost:8080/x",
        "http://foo.localhost/x",
        "http://[::1]/x",           // IPv6 loopback
        "http://[::]/x",            // IPv6 unspecified
        "http://[fe80::1]/x",       // link-local
        "http://[fc00::1]/x",       // unique-local
        "http://[ff00::1]/x",       // multicast
        "http://169.254.1.1/x",     // link-local IPv4
        "http://0.0.0.0/x",         // this-network / unspecified
        "http://224.0.0.1/x",       // multicast
        "http://255.255.255.255/x", // limited broadcast
    ];
    for url in blocked_canonical {
        let src = http_judge_pipeline(url, "");
        assert_rejected(&src, "blocked by the SSRF contract");
    }

    // Obfuscated/non-canonical spellings of loopback addresses are rejected
    // by the Round 3 strict-canonicalization teeth (the diagnostic is the
    // canonical-literal rejection, not the range classifier).
    let blocked_obfuscated = [
        ("http://2130706433/x", "non-canonical/obfuscated"), // decimal integer == 127.0.0.1
        ("http://0177.0.0.1/x", "non-canonical/obfuscated"), // leading-zero octal first component
        ("http://0x7f000001/x", "non-canonical/obfuscated"), // hex integer == 127.0.0.1
        ("http://[::ffff:127.0.0.1]/x", "IPv4-mapped or"),   // IPv4-mapped loopback
        ("http://[::ffff:7f00:1]/x", "IPv4-mapped or"),      // mapped loopback in hex groups
    ];
    for (url, needle) in blocked_obfuscated {
        let src = http_judge_pipeline(url, "");
        assert_rejected(&src, needle);
    }
}

#[test]
fn r3_http_judge_rejects_all_obfuscated_ip_literals_unconditionally() {
    // Round 3 Codex R2 P1: every non-canonical IPv4 spelling and every
    // IPv4-mapped/compatible IPv6 spelling is rejected regardless of the
    // embedded address — including public/documentation addresses such as
    // 192.0.2.10 (TEST-NET-1), which the lenient R2 parser normalized and
    // allowed.
    let obfuscated_v4 = [
        "http://3221225994",          // single decimal integer == 192.0.2.10
        "http://0300.0000.0002.0012", // leading-zero octal octets == 192.0.2.10
        "http://0xc000020a",          // single hex integer == 192.0.2.10
        "http://192.0.522",           // shortened 3-part form (last = 16-bit)
        "http://192.0.2.10.9",        // five dotted components
        "http://0xc0.0x00.0x02.0x0a", // per-octet hex
        "http://0300.0.2.10",         // mixed leading-zero octal first octet
    ];
    for url in obfuscated_v4 {
        let src = http_judge_pipeline(url, "");
        let err = expect_compile_err(&src);
        assert!(
            err.message
                .contains("non-canonical/obfuscated IPv4 literal"),
            "obfuscated IPv4 `{url}` must be rejected as non-canonical, got: {}",
            err.message
        );
    }

    let embedded_v6 = [
        "http://[::ffff:192.0.2.10]", // IPv4-mapped, dotted embedded v4
        "http://[::ffff:c000:20a]",   // IPv4-mapped, hex-group embedded v4
        "http://[::ffff:c000:020a]",  // IPv4-mapped, padded hex groups
        "http://[::192.0.2.10]",      // IPv4-compatible, dotted embedded v4
    ];
    for url in embedded_v6 {
        let src = http_judge_pipeline(url, "");
        let err = expect_compile_err(&src);
        assert!(
            err.message
                .contains("IPv4-mapped or IPv4-compatible IPv6 literal"),
            "embedded IPv6 `{url}` must be rejected unconditionally, got: {}",
            err.message
        );
    }

    // Canonical forms that the contract explicitly allows must still compile.
    for url in [
        "http://10.0.0.5",
        "http://10.0.0.5:8080/judge",
        "http://192.168.1.10/judge",
        "https://judge.spawn.internal/v1/...",
        "https://judge.spawn.internal/v1/bundle-size",
    ] {
        let src = http_judge_pipeline(url, "");
        compile_pipeline(&src)
            .unwrap_or_else(|err| panic!("canonical/allowlisted host `{url}` must compile: {err}"));
    }
}

#[test]
fn r3_cli_http_judge_obfuscated_literals_exit_1() {
    // End-to-end CLI teeth: each Codex-listed obfuscated literal makes
    // `pipeline compile` exit 1 (compile-class failure), never 0/2.
    let sandbox = CliSandbox::new();
    let out = sandbox.path("out");
    let out_s = out.display().to_string();
    let urls = [
        "http://3221225994",
        "http://0300.0000.0002.0012",
        "http://0xc000020a",
        "http://[::ffff:192.0.2.10]",
        "http://[::ffff:c000:20a]",
        "http://[::192.0.2.10]",
    ];
    for (i, url) in urls.iter().enumerate() {
        let spec = sandbox.write(&format!("obf-{i}.pipeline"), &http_judge_pipeline(url, ""));
        let spec_s = spec.display().to_string();
        let run = run_cli(&[
            "pipeline",
            "compile",
            spec_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ]);
        assert_eq!(
            run.status.code(),
            Some(1),
            "obfuscated `{url}` must exit 1; stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            stderr.contains("http_judge"),
            "diagnostic must name http_judge for `{url}`: {stderr}"
        );
    }
}

#[test]
fn r4_http_judge_trailing_dot_and_exact_numeric_label_rule() {
    // Round 4 Codex R4 P1 (fix 1): a single trailing root dot on a numeric
    // IPv4 spelling is a non-canonical literal and must be rejected; the old
    // unconditional `trim_end_matches('.')` normalized `192.0.2.10.` into the
    // accepted canonical TEST-NET literal.
    let trailing_dot_v4 = [
        "https://192.0.2.10./judge",
        "https://127.0.0.1./judge",
        "https://0300.0000.0002.0012./judge",
        "https://3221225994.",
        "https://0xc000020a.",
    ];
    for url in trailing_dot_v4 {
        let src = http_judge_pipeline(url, "");
        let err = expect_compile_err(&src);
        assert!(
            err.message
                .contains("non-canonical/obfuscated IPv4 literal"),
            "trailing-dot numeric host `{url}` must be rejected as non-canonical, got: {}",
            err.message
        );
    }

    // Malformed dot structure (multiple/leading trailing dots, empty labels,
    // bare root) fails closed as an invalid DNS host.
    for url in [
        "https://192.0.2.10../judge",
        "https://foo..bar/judge",
        "https://.leading.internal/judge",
        "https://./judge",
    ] {
        let src = http_judge_pipeline(url, "");
        assert_rejected(&src, "invalid DNS host");
    }

    // A single trailing root dot on a genuine FQDN is legal DNS syntax.
    for url in [
        "https://judge.spawn.internal./v1/judge",
        "https://judge.spawn.internal./",
    ] {
        let src = http_judge_pipeline(url, "");
        compile_pipeline(&src)
            .unwrap_or_else(|err| panic!("FQDN root-dot host `{url}` must compile: {err}"));
    }

    // Round 4 Codex R4 P1 (fix 2): the exact inet_aton/WHATWG numeric-label
    // rule classifies every listed spelling as an attempted numeric IPv4
    // literal (every label numeric, or the TLD-position label numeric).
    let numeric_attempts = [
        "http://3221225994",
        "http://0300.0000.0002.0012",
        "http://0xc000020a",
        "http://0xc0.0x00.0x02.0x0a",
        "http://192.0.522",
        "http://127.1",
        "http://foo.123",
        "http://foo.0x1",
    ];
    for url in numeric_attempts {
        let src = http_judge_pipeline(url, "");
        let err = expect_compile_err(&src);
        assert!(
            err.message
                .contains("non-canonical/obfuscated IPv4 literal"),
            "numeric-label host `{url}` must be rejected as non-canonical, got: {}",
            err.message
        );
    }

    // The R4 false-positive regression: ordinary DNS names containing hex
    // letters/digits but no `0x` prefix on any label are valid hosts.
    for url in [
        "https://abc1.cafe/judge",
        "https://dead1.beef/judge",
        "https://v2.judge.spawn.internal/v1/ok",
    ] {
        let src = http_judge_pipeline(url, "");
        compile_pipeline(&src)
            .unwrap_or_else(|err| panic!("DNS hex-label host `{url}` must compile: {err}"));
    }
}

#[test]
fn r4_cli_trailing_dot_ip_exit_1_and_hex_dns_exit_0() {
    // End-to-end CLI teeth for the headline R4 cases: the trailing-dot IP
    // spellings exit 1 with the non-canonical diagnostic, while the hex-letter
    // DNS names compile (exit 0).
    let sandbox = CliSandbox::new();
    let out = sandbox.path("out");
    let out_s = out.display().to_string();

    for (i, url) in [
        "https://192.0.2.10./judge",
        "https://127.0.0.1./judge",
        "https://0300.0000.0002.0012./judge",
    ]
    .iter()
    .enumerate()
    {
        let spec = sandbox.write(
            &format!("r4-trail-{i}.pipeline"),
            &http_judge_pipeline(url, ""),
        );
        let spec_s = spec.display().to_string();
        let run = run_cli(&[
            "pipeline",
            "compile",
            spec_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ]);
        assert_eq!(
            run.status.code(),
            Some(1),
            "trailing-dot `{url}` must exit 1; stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(
            String::from_utf8_lossy(&run.stderr).contains("non-canonical/obfuscated IPv4 literal"),
            "trailing-dot `{url}` diagnostic must name the non-canonical literal"
        );
    }

    for (i, url) in ["https://abc1.cafe/judge", "https://dead1.beef/judge"]
        .iter()
        .enumerate()
    {
        let spec = sandbox.write(
            &format!("r4-hex-{i}.pipeline"),
            &http_judge_pipeline(url, ""),
        );
        let spec_s = spec.display().to_string();
        let run = run_cli(&[
            "pipeline",
            "compile",
            spec_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ]);
        assert!(
            run.status.success(),
            "hex-letter DNS host `{url}` must compile exit 0; stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn r4_cli_fold_gate_check_keep_drift_exit_1_while_pipeline_splits_io_exit_2() {
    // Round 4 Codex R4 P1 (fix 3): the NotFound(drift,1)-vs-hard-I/O(exit 2)
    // golden-read split is scoped strictly to `pipeline check`. `fold check`
    // and `gate check` preserve their exact pre-PR behavior: a golden path
    // that is a directory (IsADirectory) is still a drift-class exit 1.
    let root = repo_root();
    let sandbox = CliSandbox::new();

    // fold check: the first artifact is `<stem>.sql`; place a directory at it.
    let fold_spec = root.join("specs/folds/r1_wire_edge.fold");
    let fold_out = sandbox.path("fold-out");
    fs::create_dir_all(fold_out.join("r1_wire_edge.sql")).expect("directory at fold golden path");
    let fold = run_cli(&[
        "fold",
        "check",
        fold_spec.to_str().expect("fold spec path utf8"),
        "--out-dir",
        fold_out.to_str().expect("fold out path utf8"),
    ]);
    assert_eq!(
        fold.status.code(),
        Some(1),
        "fold check with directory golden must keep pre-PR drift exit 1; stderr: {}",
        String::from_utf8_lossy(&fold.stderr)
    );
    assert!(
        String::from_utf8_lossy(&fold.stderr).contains("drift"),
        "fold directory-golden failure must be reported as drift: {}",
        String::from_utf8_lossy(&fold.stderr)
    );

    // gate check: the first artifact is `<stem>.ir.json`; directory at it.
    let gate_spec = root.join("specs/gates/check-json-metric.gate");
    let gate_out = sandbox.path("gate-out");
    fs::create_dir_all(gate_out.join("check-json-metric.ir.json"))
        .expect("directory at gate golden path");
    let gate = run_cli(&[
        "gate",
        "check",
        gate_spec.to_str().expect("gate spec path utf8"),
        "--out-dir",
        gate_out.to_str().expect("gate out path utf8"),
    ]);
    assert_eq!(
        gate.status.code(),
        Some(1),
        "gate check with directory golden must keep pre-PR drift exit 1; stderr: {}",
        String::from_utf8_lossy(&gate.stderr)
    );
    assert!(
        String::from_utf8_lossy(&gate.stderr).contains("drift"),
        "gate directory-golden failure must be reported as drift: {}",
        String::from_utf8_lossy(&gate.stderr)
    );

    // pipeline check: the full exit-code matrix.
    let mini = r#"
pipeline "r4-exit" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = false;
        max_timeout_s = 600;
    }
    stage "only" { kind = "build"; timeout_s = 30; action = builtin("ok"); }
}
"#;
    let pipe_spec = sandbox.write("r4-mini.pipeline", mini);
    let pipe_out = sandbox.path("pipe-out");
    let pipe_out_s = pipe_out.display().to_string();
    let pipe_spec_s = pipe_spec.display().to_string();

    let compile = run_cli(&[
        "pipeline",
        "compile",
        pipe_spec_s.as_str(),
        "--out-dir",
        pipe_out_s.as_str(),
    ]);
    assert!(
        compile.status.success(),
        "setup compile failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let artifact = pipe_out.join("r4-mini.ir.json");

    // Missing golden -> drift exit 1.
    fs::remove_file(&artifact).expect("remove golden");
    let missing_golden = run_cli(&[
        "pipeline",
        "check",
        pipe_spec_s.as_str(),
        "--out-dir",
        pipe_out_s.as_str(),
    ]);
    assert_eq!(missing_golden.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_golden.stderr).contains("drift: missing"),
        "missing pipeline golden must be drift exit 1: {}",
        String::from_utf8_lossy(&missing_golden.stderr)
    );

    // Mismatched golden -> drift exit 1.
    fs::write(&artifact, "{}\n").expect("corrupt golden");
    let mismatch = run_cli(&[
        "pipeline",
        "check",
        pipe_spec_s.as_str(),
        "--out-dir",
        pipe_out_s.as_str(),
    ]);
    assert_eq!(mismatch.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&mismatch.stderr).contains("differs"),
        "mismatched pipeline golden must be drift exit 1: {}",
        String::from_utf8_lossy(&mismatch.stderr)
    );

    // Directory at the golden path -> hard I/O exit 2 (pipeline-only split).
    fs::remove_file(&artifact).expect("remove corrupted golden");
    fs::create_dir_all(&artifact).expect("directory at pipeline golden path");
    let dir_golden = run_cli(&[
        "pipeline",
        "check",
        pipe_spec_s.as_str(),
        "--out-dir",
        pipe_out_s.as_str(),
    ]);
    assert_eq!(
        dir_golden.status.code(),
        Some(2),
        "pipeline check with directory golden must be hard-I/O exit 2; stderr: {}",
        String::from_utf8_lossy(&dir_golden.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dir_golden.stderr).contains("failed to read golden artifact"),
        "directory golden must use the Io diagnostic: {}",
        String::from_utf8_lossy(&dir_golden.stderr)
    );

    // Unreadable golden (mode 000) -> hard I/O exit 2 for a non-root user.
    fs::remove_dir(&artifact).expect("remove golden directory");
    fs::write(&artifact, b"not-json").expect("write unreadable golden");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o000))
            .expect("chmod 000 golden");
        if fs::read_to_string(&artifact).is_err() {
            let unreadable = run_cli(&[
                "pipeline",
                "check",
                pipe_spec_s.as_str(),
                "--out-dir",
                pipe_out_s.as_str(),
            ]);
            assert_eq!(
                unreadable.status.code(),
                Some(2),
                "unreadable pipeline golden must be hard-I/O exit 2; stderr: {}",
                String::from_utf8_lossy(&unreadable.stderr)
            );
        }
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o644))
            .expect("restore golden permissions");
    }

    // Missing input spec -> usage/I/O exit 2 for both check and compile.
    let missing_input = sandbox.path("no-such-spec.pipeline");
    let missing_input_s = missing_input.display().to_string();
    for sub in ["check", "compile"] {
        let run = run_cli(&[
            "pipeline",
            sub,
            missing_input_s.as_str(),
            "--out-dir",
            pipe_out_s.as_str(),
        ]);
        assert_eq!(
            run.status.code(),
            Some(2),
            "pipeline {sub} with missing input spec must exit 2; stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(
            String::from_utf8_lossy(&run.stderr).contains("failed to read"),
            "missing input spec must use the read-error diagnostic: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    // Directory as the input spec -> usage/I/O exit 2.
    let dir_input = sandbox.path("input-is-a-dir");
    fs::create_dir_all(&dir_input).expect("directory input spec");
    let dir_input_s = dir_input.display().to_string();
    let dir_input_run = run_cli(&[
        "pipeline",
        "check",
        dir_input_s.as_str(),
        "--out-dir",
        pipe_out_s.as_str(),
    ]);
    assert_eq!(
        dir_input_run.status.code(),
        Some(2),
        "pipeline check with directory input spec must exit 2; stderr: {}",
        String::from_utf8_lossy(&dir_input_run.stderr)
    );
}

#[test]
fn r2_http_judge_url_syntax_rejects_bad_scheme_userinfo_port_and_space() {
    let bad_scheme = http_judge_pipeline("ftp://judge.internal/x", "");
    assert_rejected(&bad_scheme, "uses scheme `ftp`");

    let userinfo = http_judge_pipeline("http://user:pass@judge.internal/x", "");
    assert_rejected(&userinfo, "must not contain userinfo");

    for bad_port in ["99999", "0", "abc"] {
        let url = format!("http://judge.internal:{bad_port}/x");
        let src = http_judge_pipeline(&url, "");
        assert_rejected(&src, "invalid port");
    }

    let whitespace = http_judge_pipeline("http://bad host/x", "");
    assert_rejected(&whitespace, "without whitespace or control characters");
}

#[test]
fn r2_http_judge_allows_public_dns_and_rfc1918_lan_hosts() {
    for url in [
        "https://judge.spawn.internal/v1/bundle-size",
        "https://judge.spawn.internal/v1/polyglot-quorum",
        "https://example.com/path",
        "http://10.0.0.5:8080/judge",
        "http://192.168.1.10/judge",
        "http://172.16.0.1/judge",
    ] {
        let src = http_judge_pipeline(url, "");
        let result = compile_pipeline(&src);
        assert!(
            result.is_ok(),
            "SSRF allowlist must accept `{url}`: {result:?}"
        );
    }
}

#[test]
fn r2_builtin_action_allowlist_is_exact() {
    assert_rejected(
        &doc("", &stage_with_action(r#"builtin("rust-workspace-bench")"#)),
        "unknown builtin action",
    );
    assert_rejected(
        &doc("", &stage_with_action(r#"builtin("b")"#)),
        "unknown builtin action",
    );
    // Iterate the checker's own allowlist so the test cannot drift from the
    // compiler contract.
    for name in spawn_dsl::pipeline::check::ALLOWED_BUILTINS {
        let action = format!(r#"builtin("{name}")"#);
        let src = doc("", &stage_with_action(action.as_str()));
        let result = compile_pipeline(&src);
        assert!(
            result.is_ok(),
            "allowlisted builtin `{name}` must compile: {result:?}"
        );
    }
}

#[test]
fn r2_quorum_topology_requires_distinct_non_self_prerequisites() {
    // A quorum member equal to the anchoring stage lists itself.
    let self_quorum = doc(
        r#"policy qself = quorum(1 of ["q-anchor"]);"#,
        r#"stage "q-anchor" {
            kind = "judge"; timeout_s = 10; action = builtin("ok");
            policy = qself;
        }"#,
    );
    assert_rejected(&self_quorum, "lists itself");

    // Members that are not prerequisites of the anchor are rejected.
    let non_prereq = doc(
        r#"policy q = quorum(2 of ["m1", "m2"]);"#,
        r#"stage "m1" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
        stage "m2" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
        stage "q-anchor" {
            kind = "judge"; timeout_s = 10; action = builtin("ok");
            policy = q;
        }"#,
    );
    assert_rejected(
        &non_prereq,
        "must be a direct or transitive `depends_on` prerequisite",
    );

    // A transitive prerequisite (anchor -> mid -> member) satisfies topology.
    let transitive = doc(
        r#"policy q = quorum(1 of ["m"]);"#,
        r#"stage "m" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
        stage "mid" {
            kind = "build"; timeout_s = 10; depends_on = ["m"]; action = builtin("ok");
        }
        stage "q-anchor" {
            kind = "judge"; timeout_s = 10; depends_on = ["mid"];
            action = builtin("ok"); policy = q;
        }"#,
    );
    let bundle = compile_pipeline(&transitive).expect("transitive quorum prerequisite is valid");
    assert_eq!(bundle.ir.topo_order, vec!["m", "mid", "q-anchor"]);
}

#[test]
fn r2_static_audit_stage_must_be_builtin_unconditional_and_unconditional_prereqs() {
    let wrong_action = audit_floor_pipeline(
        r#"stage "audit" {
            kind = "static_audit"; timeout_s = 10;
            action = command("true");
        }"#,
    );
    assert_rejected(
        &wrong_action,
        "must use `action = builtin(\"static_audit\")`",
    );

    let conditional_audit = audit_floor_pipeline(
        r#"stage "audit" {
            kind = "static_audit"; timeout_s = 10;
            when_changed = ["crates/**"];
            action = builtin("static_audit");
        }"#,
    );
    assert_rejected(&conditional_audit, "must have an empty `when_changed` list");

    let conditional_prereq = audit_floor_pipeline(
        r#"stage "pre" {
            kind = "build"; timeout_s = 10;
            when_changed = ["crates/**"];
            action = builtin("ok");
        }
        stage "audit" {
            kind = "static_audit"; timeout_s = 10;
            depends_on = ["pre"];
            action = builtin("static_audit");
        }"#,
    );
    assert_rejected(
        &conditional_prereq,
        "every prerequisite of the audit must also be unconditional",
    );

    // The fully conforming shape compiles.
    let conforming = audit_floor_pipeline(
        r#"stage "audit" {
            kind = "static_audit"; timeout_s = 10;
            action = builtin("static_audit");
        }"#,
    );
    let bundle = compile_pipeline(&conforming).expect("conforming static audit compiles");
    assert_eq!(bundle.ir.topo_order, vec!["audit"]);
}

#[test]
fn r2_forbid_empty_tests_requires_a_verification_stage() {
    let build_only = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "build-only" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
}
"#;
    assert_rejected(build_only, "requires at least one verification stage");

    let with_scenario = r#"
pipeline "t" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "build" { kind = "build"; timeout_s = 10; action = builtin("ok"); }
    stage "tests" { kind = "scenario"; timeout_s = 10; depends_on = ["build"]; action = builtin("ok"); }
}
"#;
    compile_pipeline(with_scenario).expect("a scenario stage satisfies forbid_empty_tests");
}

#[test]
fn r2_lexer_and_checker_caps_are_enforced() {
    // Source byte cap: a >1 MiB comment-only source fails in the lexer.
    let too_many_bytes = format!("// {}\n", "a".repeat(1_048_577));
    assert_rejected(&too_many_bytes, "MAX_SOURCE_BYTES");

    // Token cap: ~70k identifier tokens in a 140 KiB source trip the token
    // counter before the parser can make sense of the stream.
    let too_many_tokens = "a ".repeat(70_000);
    assert_rejected(&too_many_tokens, "MAX_TOKENS");

    // Per-chain combinator cap: 33 metric guards in one policy chain.
    let chain_too_long = doc(
        &format!("policy r2long = {};", metric_chain(33)),
        &builtin_stage("s1"),
    );
    assert_rejected(&chain_too_long, "MAX_STAGE_COMBINATORS = 32");

    // Expanded total cap: nine policies of 32 guards each = 288 nodes.
    let total_too_large = {
        let decls = (0..9)
            .map(|p| format!("policy r2cap{p} = {};", metric_chain(32)))
            .collect::<Vec<_>>()
            .join("\n");
        doc(&decls, &builtin_stage("s1"))
    };
    assert_rejected(&total_too_large, "MAX_TOTAL_EXPANDED_COMBINATORS = 256");

    // Boundary: exactly 32 combinators in one chain is accepted.
    let chain_at_limit = doc(
        &format!("policy r2edge = {};", metric_chain(32)),
        &builtin_stage("s1"),
    );
    compile_pipeline(&chain_at_limit).expect("32 combinators is exactly at the per-chain cap");
}

#[test]
fn r3_cli_missing_spec_and_directory_exit_2_invalid_compile_exit_1() {
    // Round 3 Codex R2 P1 (#2): a read failure on the INPUT `.pipeline`
    // path is a usage/I/O error -> exit 2 for BOTH `pipeline compile` and
    // `pipeline check`, including NotFound (missing file), IsADirectory
    // (directory path), and PermissionDenied. A source that reads but fails
    // compilation is a compile-class failure -> exit 1.
    let sandbox = CliSandbox::new();
    let out = sandbox.path("out");
    let out_s = out.display().to_string();

    let missing = sandbox.path("does-not-exist.pipeline");
    let missing_s = missing.display().to_string();
    for subcommand in ["compile", "check"] {
        let missing_run = run_cli(&[
            "pipeline",
            subcommand,
            missing_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ]);
        assert_eq!(
            missing_run.status.code(),
            Some(2),
            "missing spec under `pipeline {subcommand}` must map to exit 2: {}",
            String::from_utf8_lossy(&missing_run.stderr)
        );
        let missing_err = String::from_utf8_lossy(&missing_run.stderr);
        assert!(
            missing_err.contains("failed to read"),
            "missing spec must report a source read failure: {missing_err}"
        );
    }

    // Passing a directory as the spec is a hard IO fault -> exit 2.
    let dir_spec = sandbox.path(".");
    let dir_s = dir_spec.display().to_string();
    for subcommand in ["compile", "check"] {
        let dir_run = run_cli(&[
            "pipeline",
            subcommand,
            dir_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ]);
        assert_eq!(
            dir_run.status.code(),
            Some(2),
            "directory spec under `pipeline {subcommand}` must map to exit 2: {}",
            String::from_utf8_lossy(&dir_run.stderr)
        );
        let dir_err = String::from_utf8_lossy(&dir_run.stderr);
        assert!(
            dir_err.contains("failed to read"),
            "directory spec must map to exit 2 read failure: {dir_err}"
        );
    }

    // An existing, readable but invalid spec compiles-fails -> exit 1 for
    // both subcommands (check compiles before comparing goldens).
    let invalid = sandbox.write(
        "invalid.pipeline",
        r#"
pipeline "invalid" version 1 {
    trust_floor {
        protected_paths = ["crates/"]; min_sandbox = "strict";
        require_static_audit = false; forbid_empty_tests = false; max_timeout_s = 10;
    }
    stage "a" { kind = "build"; timeout_s = 1; action = builtin("unknown-builtin"); }
}
"#,
    );
    let invalid_s = invalid.display().to_string();
    for subcommand in ["compile", "check"] {
        let invalid_run = run_cli(&[
            "pipeline",
            subcommand,
            invalid_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ]);
        assert_eq!(
            invalid_run.status.code(),
            Some(1),
            "invalid spec under `pipeline {subcommand}` must exit 1: {}",
            String::from_utf8_lossy(&invalid_run.stderr)
        );
    }
}

#[test]
fn r3_floor_both_flags_audit_only_still_requires_verification_stage() {
    // Round 3 Codex R2 P1 (#1): the `require_static_audit` success branch
    // used to `return Ok(())`, so `forbid_empty_tests` never ran when both
    // flags were true. A pipeline with BOTH flags true and exactly one fully
    // conforming, unconditional `static_audit` stage must still fail compile
    // with the `forbid_empty_tests` verification-stage diagnostic (CLI rc1).
    let audit_only = r#"
pipeline "r3-audit-only" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "strict";
        require_static_audit = true;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "rust-static-audit" {
        kind = "static_audit";
        timeout_s = 300;
        concurrency = "serial";
        action = builtin("static_audit");
    }
}
"#;
    assert_rejected(
        audit_only,
        "forbid_empty_tests = true requires at least one verification stage",
    );

    // End-to-end CLI teeth: compile exits 1 with the floor diagnostic.
    let sandbox = CliSandbox::new();
    let spec = sandbox.write("audit-only.pipeline", audit_only);
    let out = sandbox.path("out");
    let run = run_cli(&[
        "pipeline",
        "compile",
        spec.display().to_string().as_str(),
        "--out-dir",
        out.display().to_string().as_str(),
    ]);
    assert_eq!(run.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("requires at least one verification stage"),
        "CLI must surface the forbid_empty_tests error: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    // Control: adding a verification scenario satisfies BOTH flags and compiles,
    // proving the new fall-through enforces the empty-tests tooth rather than
    // rejecting audit-only documents wholesale.
    let with_verification = r#"
pipeline "r3-audit-with-tests" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "strict";
        require_static_audit = true;
        forbid_empty_tests = true;
        max_timeout_s = 3600;
    }
    stage "rust-static-audit" {
        kind = "static_audit";
        timeout_s = 300;
        concurrency = "serial";
        action = builtin("static_audit");
    }
    stage "rust-tests" {
        kind = "scenario";
        timeout_s = 30;
        depends_on = ["rust-static-audit"];
        action = builtin("ok");
    }
}
"#;
    compile_pipeline(with_verification)
        .expect("a conforming audit plus a scenario satisfies both floor flags");
}

#[test]
fn r3_cli_golden_artifact_check_drift_vs_hard_io() {
    // Round 3 Codex R2 P1 (#3): `pipeline check` maps a missing/mismatched
    // `<stem>.ir.json` golden to exit 1 (drift), but ANY other read failure
    // (the golden path is a directory, permission denied, ...) is a hard I/O
    // fault -> exit 2.
    let sandbox = CliSandbox::new();
    let src = r#"
pipeline "r3-golden-io" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = false;
        max_timeout_s = 600;
    }
    stage "only" { kind = "build"; timeout_s = 30; action = builtin("ok"); }
}
"#;
    let spec = sandbox.write("r3-golden-io.pipeline", src);
    let spec_s = spec.display().to_string();
    let out = sandbox.path("out");
    let out_s = out.display().to_string();
    let artifact = out.join("r3-golden-io.ir.json");
    let check = || {
        run_cli(&[
            "pipeline",
            "check",
            spec_s.as_str(),
            "--out-dir",
            out_s.as_str(),
        ])
    };

    // Case 1: missing `.ir.json` golden -> rc1 with a `drift: missing` line.
    let missing = check();
    assert_eq!(missing.status.code(), Some(1));
    let err = String::from_utf8_lossy(&missing.stderr);
    assert!(err.contains("drift: missing"), "missing golden: {err}");

    // Materialize the golden with a successful compile.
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
    assert!(artifact.is_file(), "compile must write the golden artifact");

    // Case 2: mismatched golden contents -> rc1 with a `drift ... differs` line.
    fs::write(&artifact, "{}\n").expect("corrupt golden");
    let mismatch = check();
    assert_eq!(mismatch.status.code(), Some(1));
    let err = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        err.contains("drift") && err.contains("differs"),
        "mismatched golden must report drift/differs: {err}"
    );

    // Case 3: an existing DIRECTORY at the `<stem>.ir.json` path -> hard I/O
    // -> rc2 (IsADirectory is not NotFound).
    fs::remove_file(&artifact).expect("remove file golden");
    fs::create_dir_all(&artifact).expect("create directory at golden path");
    let dir_golden = check();
    assert_eq!(dir_golden.status.code(), Some(2));
    let err = String::from_utf8_lossy(&dir_golden.stderr);
    assert!(
        err.contains("failed to read golden artifact"),
        "directory golden must be a hard I/O exit 2: {err}"
    );
    fs::remove_dir(&artifact).expect("remove the directory-at-golden-path");
}

#[cfg(unix)]
#[test]
fn r3_cli_golden_unreadable_artifact_exit_2_when_not_root() {
    // Case 4: a `chmod 000` golden is unreadable by the test user -> rc2
    // (PermissionDenied is a hard I/O fault, not drift). When the suite runs
    // as root (CAP_DAC_OVERRIDE bypasses mode bits) the case is skipped; the
    // directory case in `r3_cli_golden_artifact_check_drift_vs_hard_io` still
    // pins the exit-2 mapping for non-NotFound read errors.
    use std::os::unix::fs::PermissionsExt;

    let sandbox = CliSandbox::new();
    let src = r#"
pipeline "r3-unread" version 1 {
    trust_floor {
        protected_paths = ["crates/"];
        min_sandbox = "build";
        require_static_audit = false;
        forbid_empty_tests = false;
        max_timeout_s = 600;
    }
    stage "only" { kind = "build"; timeout_s = 30; action = builtin("ok"); }
}
"#;
    let spec = sandbox.write("r3-unread.pipeline", src);
    let spec_s = spec.display().to_string();
    let out = sandbox.path("out");
    let out_s = out.display().to_string();
    let artifact = out.join("r3-unread.ir.json");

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

    let mut perms = fs::metadata(&artifact).expect("stat golden").permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&artifact, perms).expect("chmod 000 golden");

    if fs::read_to_string(&artifact).is_ok() {
        // Running with privileges that bypass DAC mode bits (root): restore
        // and skip the permission assertion.
        let mut perms = fs::metadata(&artifact).expect("stat golden").permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&artifact, perms).expect("restore golden mode");
        return;
    }

    let run = run_cli(&[
        "pipeline",
        "check",
        spec_s.as_str(),
        "--out-dir",
        out_s.as_str(),
    ]);
    assert_eq!(run.status.code(), Some(2));
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(
        err.contains("failed to read golden artifact"),
        "unreadable golden must be a hard I/O exit 2: {err}"
    );

    let mut perms = fs::metadata(&artifact).expect("stat golden").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&artifact, perms).expect("restore golden mode");
}

#[test]
fn r2_committed_plugin_sha_pins_match_disk_sha256sum() {
    let root = repo_root();
    let cases = [
        (
            "specs/generated/gates/040-queue-core.sh",
            "9b216e59aafb7bc9e58ccd8fd345c13120c431ae76ac97028759d3f7fb9f4e3d",
        ),
        (
            "rsi/scenarios/check-clippy.sh",
            "c4752128bc1086419fde550ca63841e0abec0dbe6b07231bcdb67a49af085ca3",
        ),
        (
            "rsi/scenarios/check-web.sh",
            "5b71bca50c1782fe4df9e816a18641d86eff8804d50d001c41041f4c16792845",
        ),
        (
            "specs/pipelines/plugins/py-hot-reload.sh",
            "cf43e3d47a1538c215195916f64df9cd53cfda9f4d31db7645bb29a01b21ad22",
        ),
        (
            "specs/pipelines/plugins/go-hot-reload.sh",
            "12d91e57eed822c2f613fbdc70157d1ad7ab1889e063329380c588b445547982",
        ),
        (
            "specs/pipelines/plugins/rust-hot-reload.sh",
            "b39886f69e573c2df81196e8a6385a2f83dc5f15d58c631e266e81aa05712264",
        ),
        (
            "specs/pipelines/plugins/rust-latency-bench.sh",
            "2cf64c5a33e00e6c627d6966fef0985d43147678ab06c915782d671329dfb727",
        ),
    ];
    for (rel, expected) in cases {
        let output = Command::new("sha256sum")
            .arg(root.join(rel))
            .output()
            .expect("sha256sum binary must be available");
        assert!(
            output.status.success(),
            "sha256sum failed for {rel}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let digest = stdout
            .split_whitespace()
            .next()
            .unwrap_or_else(|| panic!("sha256sum produced no digest for {rel}"));
        assert_eq!(digest, expected, "committed sha256 pin mismatch for {rel}");
    }
}
