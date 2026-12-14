//! Black-box integration tests for `spawn features check --deps/--purity`,
//! `spawn features generate`, `spawn features sync`, `spawn features scan --snapshot`,
//! `spawn features landings`, `spawn features plan-waves`, and the permanent
//! `registry.json` verification ratchet.

#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use spawn_core::coord::Text;
use spawn_core::feature_coverage::{
    FeatureCheck, FeatureKind, FeatureNode, FeatureRegistry, SCHEMA_VERSION,
};

struct Project(PathBuf);

impl Project {
    fn new(name: &str, table: &[(&str, &str)]) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "spawn-features-sync-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for (path, text) in table {
            write_file(&root, path, text);
        }
        Self(root)
    }

    fn s(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    fn p(&self, rel: &str) -> String {
        self.0.join(rel).to_string_lossy().into_owned()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn_features(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("features")
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .expect("run spawn features")
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, content).unwrap();
}

fn json_out(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "bad json ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn assert_mode_644(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
    #[cfg(not(unix))]
    let _ = path;
}

const POLYGLOT_REPO: &[(&str, &str)] = &[
    ("README.md", "# Polyglot App\n"),
    ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\"]\n"),
    (
        "core/Cargo.toml",
        "[package]\nname = \"fx-core\"\nversion = \"0.1.0\"\n",
    ),
    (
        "core/src/lib.rs",
        "pub fn ping() -> &'static str { \"pong\" }\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = \"fx-app\"\nversion = \"0.1.0\"\n[dependencies]\nfx-core = { path = \"../core\" }\n",
    ),
    (
        "app/src/main.rs",
        "use fx_core::ping;\nfn main() { let _ = ping(); }\n",
    ),
    (
        "web/package.json",
        "{ \"name\": \"@fx/web\", \"type\": \"module\", \"main\": \"./src/index.ts\" }\n",
    ),
    (
        "web/tsconfig.json",
        "{ \"compilerOptions\": { \"target\": \"ES2022\" } }\n",
    ),
    (
        "web/src/index.ts",
        "import { format } from './util';\nexport const out = format('ok');\n",
    ),
    (
        "web/src/util.ts",
        "export const format = (s: string) => s;\n",
    ),
    ("py/pyproject.toml", "[project]\nname = \"py-billing\"\n"),
    ("py/billing/__init__.py", "from .calc import total\n"),
    ("py/billing/calc.py", "def total(x):\n    return x\n"),
    (
        "py/billing/api.py",
        "from .calc import total\ndef run():\n    return total(1)\n",
    ),
];

#[test]
fn generate_and_scan_snapshot_polyglot_registry_contract() {
    let project = Project::new("generate-polyglot", POLYGLOT_REPO);
    let root_s = project.s();
    let reg_path = project.0.join("docs/feature-map/registry.json");

    let dry = spawn_features(&["generate", "--root", &root_s]);
    assert!(dry.status.code() == Some(0) && !reg_path.exists());
    let dry_json = json_out(&dry);
    assert_eq!(
        (&dry_json["dry_run"], &dry_json["purity"]["counts"]["error"]),
        (&json!(true), &json!(0))
    );

    assert_eq!(
        spawn_features(&["generate", "--root", &root_s, "--apply", "--json"])
            .status
            .code(),
        Some(0)
    );
    assert!(reg_path.exists());
    let again = spawn_features(&["generate", "--root", &root_s, "--apply"]);
    assert!(
        again.status.code() == Some(1)
            && String::from_utf8_lossy(&again.stderr).contains("--force")
    );
    assert_eq!(
        spawn_features(&["generate", "--root", &root_s, "--apply", "--force"])
            .status
            .code(),
        Some(0)
    );

    let chk = spawn_features(&[
        "check", "--root", &root_s, "--deps", "enforce", "--purity", "enforce", "--json",
    ]);
    let cj = json_out(&chk);
    assert_eq!(chk.status.code(), Some(0), "{cj:#}");
    assert_eq!(
        (
            &cj["counts"]["unassociated_wild"],
            &cj["counts"]["stale_references"],
            &cj["counts"]["orphan_features"],
            &cj["deps_enforced_violations"],
            &cj["purity"]["counts"]["error"]
        ),
        (&json!(0), &json!(0), &json!(0), &json!([]), &json!(0))
    );

    let out_dir = Project::new("scan-snapshot-out", &[]);
    let out_file = out_dir.0.join("nested/feature-coverage.json");
    let (out_s, reg_s) = (
        out_file.to_string_lossy().into_owned(),
        project.p("docs/feature-map/registry.json"),
    );
    let snap = spawn_features(&[
        "scan",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--snapshot",
        "--out",
        &out_s,
    ]);
    assert!(snap.status.code() == Some(0) && snap.stdout.is_empty() && out_file.is_file());
    assert_mode_644(&out_file);
    let payload: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(
        (
            &payload["root"],
            &payload["registry_path"],
            &payload["registry_writable"]
        ),
        (&json!(root_s), &json!(reg_s), &json!(false))
    );
    assert!(
        payload["read_only_reason"]
            .as_str()
            .is_some_and(|r| !r.trim().is_empty())
    );
    assert!(
        payload["report"]["counts"]["in_scope"]
            .as_u64()
            .is_some_and(|n| n > 0)
    );
    assert!(
        payload["features"]
            .as_array()
            .is_some_and(|f| !f.is_empty())
    );
}

#[test]
fn sync_preserves_manual_semantics_and_assigns_wild_by_affinity_then_cohesion() {
    let project = Project::new(
        "sync-preserve",
        &[
            ("py/pyproject.toml", "[project]\nname = \"worker-svc\"\n"),
            ("py/worker/__init__.py", ""),
            ("py/worker/run.py", "def execute():\n    return 42\n"),
            ("docs/guide.md", "# Guide\n"),
        ],
    );
    let root_s = project.s();
    let reg_path = project.0.join("docs/feature-map/registry.json");
    let reg = json!({
        "schema_version": 1, "initiative_id": "custom",
        "boundary": {"project_name": "custom", "description": "fixture", "included_categories": ["tracked-source", "docs"], "exclusions": []},
        "features": [
            {"id": "domain-platform", "title": "Platform Domain", "kind": "domain", "parent": null, "summary": "Custom", "files": [], "relations": [], "provenance": {}},
            {"id": "cap-custom-worker", "title": "Hand-Curated Async Worker", "kind": "capability", "parent": "domain-platform", "summary": "Preserved manual worker description.",
             "files": ["py/pyproject.toml", "py/worker/__init__.py", "py/worker/deleted_old.py", "py/worker/run.py"],
             "relations": [], "provenance": {"tests": ["py/worker/deleted_test.py", "pytest -q"], "commits": ["abc1234"]}},
            {"id": "cap-custom-docs", "title": "Hand-Curated Docs", "kind": "capability", "parent": "domain-platform", "summary": "Preserved docs.",
             "files": ["docs/feature-map/registry.json", "docs/guide.md"], "relations": [], "provenance": {}}
        ]
    });
    write_file(
        &project.0,
        "docs/feature-map/registry.json",
        &serde_json::to_string_pretty(&reg).unwrap(),
    );
    write_file(
        &project.0,
        "hooks/trigger.py",
        "from worker.run import execute\nexecute()\n",
    );
    write_file(&project.0, "py/worker/README.txt", "worker notes\n");

    let before = std::fs::read_to_string(&reg_path).unwrap();
    let dry = spawn_features(&["sync", "--root", &root_s, "--json"]);
    assert!(dry.status.code() == Some(0) && std::fs::read_to_string(&reg_path).unwrap() == before);
    let dj = json_out(&dry);
    assert_eq!(
        (&dj["changed"], &dj["applied"]),
        (&json!(true), &json!(false))
    );

    let apply = spawn_features(&["sync", "--root", &root_s, "--apply", "--json"]);
    assert_eq!(apply.status.code(), Some(0));
    let sj = json_out(&apply);
    assert_eq!(
        (
            &sj["applied"],
            &sj["counts_after"]["unassociated_wild"],
            &sj["counts_after"]["stale_references"],
            &sj["purity"]["counts"]["error"]
        ),
        (&json!(true), &json!(0), &json!(0), &json!(0))
    );
    let assigned = sj["wild_assigned"].as_array().unwrap();
    let find = |p: &str| assigned.iter().find(|a| a["path"] == p).unwrap();
    assert_eq!(
        (
            &find("hooks/trigger.py")["feature_id"],
            &find("hooks/trigger.py")["strategy"]
        ),
        (&json!("cap-custom-worker"), &json!("code_graph_affinity"))
    );
    assert_eq!(
        (
            &find("py/worker/README.txt")["feature_id"],
            &find("py/worker/README.txt")["strategy"]
        ),
        (&json!("cap-custom-worker"), &json!("directory_cohesion"))
    );

    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&reg_path).unwrap()).unwrap();
    let worker = saved["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "cap-custom-worker")
        .unwrap();
    assert_eq!(
        (
            &worker["title"],
            &worker["summary"],
            &worker["provenance"]["tests"],
            &worker["provenance"]["commits"]
        ),
        (
            &json!("Hand-Curated Async Worker"),
            &json!("Preserved manual worker description."),
            &json!(["pytest -q"]),
            &json!(["abc1234"])
        )
    );
}

#[test]
fn check_deps_waivers_purity_and_plan_waves_contract() {
    let p_deps = Project::new(
        "deps-policy",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\"]\n"),
            (
                "core/Cargo.toml",
                "[package]\nname = \"fx-core\"\nversion = \"0.1.0\"\n",
            ),
            ("core/src/lib.rs", "pub fn ok() -> i32 { 1 }\n"),
            (
                "app/Cargo.toml",
                "[package]\nname = \"fx-app\"\nversion = \"0.1.0\"\n[dependencies]\nfx-core = { path = \"../core\" }\n",
            ),
            (
                "app/src/main.rs",
                "use fx_core::ok;\nfn main() { let _ = ok(); }\n",
            ),
        ],
    );
    let mut reg = json!({
        "schema_version": 1, "initiative_id": "fx",
        "boundary": {"project_name": "fx", "description": "fixture", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "dom-fx", "title": "FX", "kind": "domain", "summary": "", "files": [], "relations": []},
            {"id": "cap-app", "title": "App", "kind": "capability", "parent": "dom-fx", "summary": "", "files": ["Cargo.toml", "app/Cargo.toml", "app/src/main.rs", "registry.json"], "relations": []},
            {"id": "cap-core", "title": "Core", "kind": "capability", "parent": "dom-fx", "summary": "", "files": ["core/Cargo.toml", "core/src/lib.rs"], "relations": []}
        ]
    });
    write_file(&p_deps.0, "registry.json", &reg.to_string());
    let (rs, regs) = (p_deps.s(), p_deps.p("registry.json"));
    let chk = |extra: &[&str]| {
        let mut a = vec!["check", "--root", &rs, "--registry", &regs];
        a.extend_from_slice(extra);
        spawn_features(&a)
    };
    let rep = chk(&["--deps", "report", "--json"]);
    assert!(
        rep.status.code() == Some(0)
            && json_out(&rep)["deps_truth"]["counts"]["by_code"]["under_declared"] == 1
    );
    assert_eq!(chk(&["--deps", "enforce", "--json"]).status.code(), Some(1));
    for (file, until) in [
        ("active.json", "2099-12-31"),
        ("expired.json", "2020-01-01"),
    ] {
        write_file(&p_deps.0, file, &json!({"waivers": [{"code": "under_declared", "from": "cap-app", "to": "cap-core", "reason": "w", "until": until}]}).to_string());
    }
    reg["features"][1]["files"]
        .as_array_mut()
        .unwrap()
        .extend([json!("active.json"), json!("expired.json")]);
    write_file(&p_deps.0, "registry.json", &reg.to_string());
    assert_eq!(
        chk(&["--deps", "enforce", "--policy", &p_deps.p("active.json")])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        chk(&["--deps", "enforce", "--policy", &p_deps.p("expired.json")])
            .status
            .code(),
        Some(1)
    );
    verify_purity_gates();
}

fn verify_purity_gates() {
    let p_pur = Project::new(
        "purity-gates",
        &[
            ("README.md", "# x\n"),
            ("alpha/a.rs", "pub fn a() {}\n"),
            ("beta/b.rs", "pub fn b() {}\n"),
            ("gamma/c.rs", "pub fn c() {}\n"),
            ("docs/guide.md", "# Guide\n"),
        ],
    );
    let mut doc = json!({
        "schema_version": 1, "initiative_id": "fx",
        "boundary": {"project_name": "fx", "description": "", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "dom-fx", "title": "FX", "kind": "domain", "summary": "", "files": ["README.md"], "relations": []},
            {"id": "cap-misc", "title": "Miscellaneous", "kind": "capability", "parent": "dom-fx", "summary": "", "files": ["alpha/a.rs", "beta/b.rs", "gamma/c.rs", "docs/guide.md", "registry.json"], "relations": []}
        ]
    });
    write_file(&p_pur.0, "registry.json", &doc.to_string());
    let (root_s, reg_s) = (p_pur.s(), p_pur.p("registry.json"));
    let report = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--purity",
        "report",
        "--json",
    ]);
    assert_eq!(report.status.code(), Some(0));
    let bc = &json_out(&report)["purity"]["counts"]["by_code"];
    assert_eq!(
        (
            &bc["domain_direct_files"],
            &bc["catch_all_bucket"],
            &bc["unrelated_directory_span"]
        ),
        (&json!(1), &json!(1), &json!(1))
    );
    assert_eq!(
        spawn_features(&[
            "check",
            "--root",
            &root_s,
            "--registry",
            &reg_s,
            "--purity",
            "enforce",
            "--json"
        ])
        .status
        .code(),
        Some(1)
    );
    doc["features"][1]["files"] = json!(["docs/*.md"]);
    write_file(&p_pur.0, "glob.json", &doc.to_string());
    let g = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &p_pur.p("glob.json"),
        "--purity",
        "report",
        "--json",
    ]);
    assert_eq!(
        json_out(&g)["purity"]["counts"]["by_code"]["glob_catch_all"],
        1
    );
}

#[test]
fn cli_plan_waves_excludes_test_only_cycle_and_orders_production_waves() {
    let ws = Project::new(
        "prod-waves",
        &[
            (
                "crates/core/Cargo.toml",
                "[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\n[dev-dependencies]\ndemo-app = { path = \"../app\" }\n",
            ),
            (
                "crates/core/src/lib.rs",
                "mod unit_tests;\npub fn core_fn() -> u32 { 1 }\n",
            ),
            (
                "crates/core/src/unit_tests.rs",
                "use demo_app::app_fn;\npub fn helper() -> u32 { app_fn() }\n",
            ),
            (
                "crates/core/tests/it.rs",
                "use demo_app::app_fn;\n#[test]\nfn it_checks() { assert_eq!(app_fn(), 2); }\n",
            ),
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"demo-app\"\nversion = \"0.1.0\"\n[dependencies]\ndemo-core = { path = \"../core\" }\n",
            ),
            (
                "crates/app/src/lib.rs",
                "pub fn app_fn() -> u32 { demo_core::core_fn() + 1 }\n",
            ),
        ],
    );
    write_file(&ws.0, "docs/feature-map/registry.json", &json!({
        "schema_version": 1, "initiative_id": "e2e-waves",
        "boundary": {"project_name": "DemoWorkspace", "description": "waves", "included_categories": ["src"], "exclusions": [{"id": "target-build-output", "pattern": "target/**", "category": "build-artifact", "reason": "Cargo"}]},
        "features": [
            {"id": "feat-core", "title": "Core", "kind": "capability", "summary": "Core", "files": ["crates/core/src/lib.rs", "crates/core/src/unit_tests.rs"], "relations": [], "provenance": {}},
            {"id": "feat-app", "title": "App", "kind": "capability", "summary": "App", "files": ["crates/app/src/lib.rs"], "relations": [], "provenance": {}}
        ]
    }).to_string());
    let out = spawn_features(&[
        "plan-waves",
        "--root",
        &ws.s(),
        "--registry",
        &ws.p("docs/feature-map/registry.json"),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = json_out(&out);
    assert_eq!(
        (
            &body["project"],
            &body["feature_count"],
            &body["cycle_nodes"],
            &body["production_edges"],
            &body["waves"],
            &body["dag_wave_count"],
            &body["dag_critical_path_len"]
        ),
        (
            &json!("DemoWorkspace"),
            &json!(2),
            &json!([]),
            &json!([{"from": "feat-app", "to": "feat-core", "file_edges": 1}]),
            &json!([["feat-core"], ["feat-app"]]),
            &json!(3),
            &json!(3)
        )
    );
    assert!(
        body["excluded_test_edges"].as_u64().unwrap_or(0) >= 2,
        "{body}"
    );
}

fn git_at(dir: &Path, at: i64, args: &[&str]) -> String {
    let date = format!("@{at} +0000");
    let out = spawn_host::test_git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

const LANDINGS_REGISTRY: &str = r#"{
  "schema_version": 1, "initiative_id": "custom",
  "boundary": {"project_name": "custom", "description": "fixture", "included_categories": ["tracked-source", "docs"], "exclusions": []},
  "features": [
    {"id": "cap-a", "title": "A", "kind": "capability", "parent": null, "summary": "", "files": ["crates/a/src/lib.rs", "docs/a.md"], "relations": [], "provenance": {}},
    {"id": "cap-never", "title": "Never", "kind": "capability", "parent": null, "summary": "", "files": ["crates/never/src/lib.rs"], "relations": [], "provenance": {}}
  ]
}
"#;

#[test]
fn landings_lists_each_cards_first_parent_commits_and_refuses_a_shallow_clone() {
    let project = Project::new(
        "landings",
        &[
            ("crates/a/src/lib.rs", "a\n"),
            ("docs/feature-map/registry.json", LANDINGS_REGISTRY),
        ],
    );
    let repo = &project.0;
    git_at(repo, 1_000, &["init", "-q", "-b", "main"]);
    git_at(repo, 1_000, &["add", "-A"]);
    git_at(repo, 1_000, &["commit", "-q", "-m", "init"]);
    let init = git_at(repo, 1_000, &["rev-parse", "HEAD"]);
    write_file(repo, "docs/a.md", "only a doc\n");
    git_at(repo, 2_000, &["add", "-A"]);
    git_at(repo, 2_000, &["commit", "-q", "-m", "docs: a (#11)"]);
    write_file(repo, "crates/a/src/lib.rs", "a2\n");
    git_at(repo, 3_000, &["commit", "-q", "-am", "a: second (#12)"]);
    let second = git_at(repo, 3_000, &["rev-parse", "HEAD"]);
    let root_s = project.s();

    let out_dir = Project::new("landings-out", &[]);
    let out_file = out_dir.0.join("release/feature-landings.json");
    let written = spawn_features(&[
        "landings",
        "--root",
        &root_s,
        "--out",
        &out_file.to_string_lossy(),
    ]);
    assert!(written.status.code() == Some(0) && written.stdout.is_empty());
    assert_mode_644(&out_file);
    let payload: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(
        payload,
        json!({
            "schema_version": 1, "head": second, "registry_sha256": sha256_hex(LANDINGS_REGISTRY.as_bytes()),
            "deliverables": {"cap-a": ["crates/a/src/lib.rs"], "cap-never": ["crates/never/src/lib.rs"]},
            "cards": {"cap-a": [{"sha": second, "at_ms": 3_000_000, "pr": 12}, {"sha": init, "at_ms": 1_000_000, "pr": null}], "cap-never": []}
        })
    );
    let printed = spawn_features(&["landings", "--root", &root_s]);
    assert_eq!(
        (printed.status.code(), json_out(&printed)),
        (Some(0), payload)
    );

    for args in [
        vec!["landings", "--root", root_s.as_str(), "--what"],
        vec!["landings", "--root"],
    ] {
        let refused = spawn_features(&args);
        assert!(
            refused.status.code() != Some(0) && !refused.stderr.is_empty(),
            "{args:?}"
        );
    }
    let shallow = Project::new("landings-shallow", &[]);
    git_at(
        &shallow.0,
        4_000,
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &format!("file://{root_s}"),
            "clone",
        ],
    );
    let cut = spawn_features(&["landings", "--root", &shallow.p("clone")]);
    assert!(
        cut.status.code() != Some(0) && String::from_utf8_lossy(&cut.stderr).contains("shallow")
    );
}

fn validate_node_verification(repo_root: &Path, node: &FeatureNode) -> Result<(), String> {
    let Some(spec) = node.verification() else {
        return if node.kind == FeatureKind::Domain {
            Ok(())
        } else {
            Err(format!("`{}` lacks verification", node.id))
        };
    };
    match &spec.check {
        FeatureCheck::Scenario { name } => {
            Text::<200>::new(name).map_err(|e| format!("`{}` scenario: {e}", node.id))?;
            let t = name.trim();
            let rel = t.strip_prefix("rsi/scenarios/").unwrap_or(t);
            let rel = rel.strip_suffix(".sh").unwrap_or(rel);
            if rel.is_empty()
                || rel.starts_with('/')
                || rel.contains('\\')
                || !Path::new(rel)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return Err(format!("`{}` invalid scenario token {name:?}", node.id));
            }
            let path = repo_root.join("rsi/scenarios").join(format!("{rel}.sh"));
            if !std::fs::symlink_metadata(&path)
                .map_err(|e| format!("missing {}: {e}", path.display()))?
                .file_type()
                .is_file()
            {
                return Err(format!("{} is not a regular file", path.display()));
            }
        }
        FeatureCheck::Check { name } | FeatureCheck::Test { command: name } => {
            if name.trim().is_empty() {
                return Err(format!("`{}` empty check/test", node.id));
            }
            Text::<200>::new(name).map_err(|e| format!("`{}` invalid check/test: {e}", node.id))?;
        }
        FeatureCheck::Review {} => {}
    }
    for inv in &spec.invariants {
        let t = inv.trim();
        if !matches!(
            t,
            "leases_respected" | "registry_covers_files" | "base_tests_kept" | "no_build_time_code"
        ) {
            return Err(format!("`{}` unsupported invariant {t:?}", node.id));
        }
    }
    Ok(())
}

fn count_undefined_single_truth_nodes(registry: &FeatureRegistry) -> usize {
    let by_id: BTreeMap<&str, _> = registry
        .features
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for n in &registry.features {
        if let Some(p) = n.parent.as_deref()
            && by_id.contains_key(p)
            && p != n.id
        {
            children.entry(p).or_default().push(n.id.as_str());
        }
    }
    let has_defined = |id: &str| {
        let (mut stack, mut seen) = (vec![id], BTreeSet::new());
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            if cur != id && by_id.get(cur).is_some_and(|n| n.verification().is_some()) {
                return true;
            }
            if let Some(kids) = children.get(cur) {
                stack.extend(kids.iter().copied());
            }
        }
        false
    };
    registry
        .features
        .iter()
        .filter(|n| {
            n.verification().is_none() && (n.kind != FeatureKind::Domain || !has_defined(&n.id))
        })
        .count()
}

/// Permanent CI ratchet: every non-domain feature in `docs/feature-map/registry.json`
/// declares a valid `verification` spec, every `Scenario` resolves to a regular `.sh`
/// under `rsi/scenarios/`, Single Truth rollup yields 0 `undefined` nodes, and
/// `spawn features check --deps enforce --purity enforce` passes cleanly.
#[test]
fn registry_verification_coverage_ratchet_enforces_complete_specs_and_scenarios() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let reg_path = repo_root.join("docs/feature-map/registry.json");
    let registry: FeatureRegistry =
        serde_json::from_str(&std::fs::read_to_string(&reg_path).unwrap()).unwrap();
    assert_eq!(registry.schema_version, SCHEMA_VERSION);
    let domains = registry
        .features
        .iter()
        .filter(|n| n.kind == FeatureKind::Domain)
        .count();
    assert!(domains >= 8 && registry.features.len().saturating_sub(domains) >= 44);
    for node in &registry.features {
        validate_node_verification(&repo_root, node)
            .unwrap_or_else(|e| panic!("ratchet failure: {e}"));
    }
    assert_eq!(count_undefined_single_truth_nodes(&registry), 0);

    let (rs, regs) = (
        repo_root.to_string_lossy().into_owned(),
        reg_path.to_string_lossy().into_owned(),
    );
    let chk = spawn_features(&[
        "check",
        "--root",
        &rs,
        "--registry",
        &regs,
        "--deps",
        "enforce",
        "--purity",
        "enforce",
        "--json",
    ]);
    let cj = json_out(&chk);
    assert_eq!(
        chk.status.code(),
        Some(0),
        "{}\n{cj:#}",
        String::from_utf8_lossy(&chk.stderr)
    );
    assert_eq!(
        (
            &cj["counts"]["unassociated_wild"],
            &cj["counts"]["stale_references"],
            &cj["counts"]["orphan_features"],
            &cj["counts"]["invalid_relations"],
            &cj["deps_enforced_violations"],
            &cj["purity"]["counts"]["error"]
        ),
        (
            &json!(0),
            &json!(0),
            &json!(0),
            &json!(0),
            &json!([]),
            &json!(0)
        )
    );
}
