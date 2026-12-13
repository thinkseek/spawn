//! Black-box integration tests for `spawn features check --deps/--purity`,
//! `spawn features generate`, `spawn features sync` (Issue #100 PR 5) and
//! `spawn features landings`. No store is opened (`env_clear()` + `PATH`).

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Project(PathBuf);

impl Project {
    fn new(name: &str, table: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "spawn-features-sync-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        for (path, text) in table {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            std::fs::write(file, text).expect("write fixture file");
        }
        Self(root)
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
    std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
    std::fs::write(full, content).expect("write");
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
        "pub fn ping() -> &'static str {\n    \"pong\"\n}\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = \"fx-app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfx-core = { path = \"../core\" }\n",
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
fn generate_builds_pure_acyclic_polyglot_registry_and_enforces_cleanly() {
    let project = Project::new("generate-polyglot", POLYGLOT_REPO);
    let root_s = project.0.to_string_lossy().into_owned();
    let reg_path = project.0.join("docs/feature-map/registry.json");

    // 1. Default dry-run prints valid JSON without writing to disk.
    let dry = spawn_features(&["generate", "--root", &root_s]);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!reg_path.exists(), "dry-run must not write registry.json");
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).expect("dry json");
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["purity"]["counts"]["error"], 0);

    // 2. --apply writes registry atomically; re-running without --force refuses overwrite.
    let apply = spawn_features(&["generate", "--root", &root_s, "--apply", "--json"]);
    assert_eq!(
        apply.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    assert!(reg_path.exists(), "--apply must write registry.json");
    let again = spawn_features(&["generate", "--root", &root_s, "--apply"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&again.stderr).contains("--force"));
    let forced = spawn_features(&["generate", "--root", &root_s, "--apply", "--force"]);
    assert_eq!(forced.status.code(), Some(0));

    // 3. Generated registry immediately passes full check (--deps enforce + --purity enforce).
    let chk = spawn_features(&[
        "check", "--root", &root_s, "--deps", "enforce", "--purity", "enforce", "--json",
    ]);
    let chk_err = String::from_utf8_lossy(&chk.stderr);
    let chk_json: serde_json::Value = serde_json::from_slice(&chk.stdout).expect("check json");
    assert_eq!(chk.status.code(), Some(0), "{chk_err}\n{chk_json:#}");
    assert_eq!(chk_json["counts"]["unassociated_wild"], 0);
    assert_eq!(chk_json["counts"]["stale_references"], 0);
    assert_eq!(chk_json["counts"]["orphan_features"], 0);
    assert_eq!(chk_json["deps_enforced_violations"], serde_json::json!([]));
    assert_eq!(chk_json["purity"]["counts"]["error"], 0);
}

fn sync_fixture_registry() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "initiative_id": "custom",
        "boundary": {
            "project_name": "custom",
            "description": "fixture",
            "included_categories": ["tracked-source", "docs"],
            "exclusions": []
        },
        "features": [
            {
                "id": "domain-platform",
                "title": "Platform Domain",
                "kind": "domain",
                "parent": null,
                "summary": "Custom domain summary",
                "files": [],
                "relations": [],
                "provenance": {}
            },
            {
                "id": "cap-custom-worker",
                "title": "Hand-Curated Async Worker",
                "kind": "capability",
                "parent": "domain-platform",
                "summary": "Preserved manual worker description.",
                "files": [
                    "py/pyproject.toml",
                    "py/worker/__init__.py",
                    "py/worker/deleted_old.py",
                    "py/worker/run.py"
                ],
                "relations": [],
                "provenance": {
                    "tests": ["py/worker/deleted_test.py", "pytest -q"],
                    "commits": ["abc1234"]
                }
            },
            {
                "id": "cap-custom-docs",
                "title": "Hand-Curated Docs",
                "kind": "capability",
                "parent": "domain-platform",
                "summary": "Preserved docs description.",
                "files": ["docs/feature-map/registry.json", "docs/guide.md"],
                "relations": [],
                "provenance": {}
            }
        ]
    })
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
    let root_s = project.0.to_string_lossy().into_owned();
    let reg_path = project.0.join("docs/feature-map/registry.json");
    write_file(
        &project.0,
        "docs/feature-map/registry.json",
        &serde_json::to_string_pretty(&sync_fixture_registry()).expect("json"),
    );

    write_file(
        &project.0,
        "hooks/trigger.py",
        "from worker.run import execute\nexecute()\n",
    );
    write_file(&project.0, "py/worker/README.txt", "worker notes\n");

    let before_disk = std::fs::read_to_string(&reg_path).expect("read");
    let dry = spawn_features(&["sync", "--root", &root_s, "--json"]);
    assert_eq!(dry.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&reg_path).expect("read after dry"),
        before_disk
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).expect("dry sync json");
    assert_eq!(dry_json["changed"], true);
    assert_eq!(dry_json["applied"], false);

    let apply = spawn_features(&["sync", "--root", &root_s, "--apply", "--json"]);
    assert_eq!(apply.status.code(), Some(0));
    let sync_json: serde_json::Value = serde_json::from_slice(&apply.stdout).expect("sync json");
    assert_eq!(sync_json["applied"], true);
    assert_eq!(sync_json["counts_after"]["unassociated_wild"], 0);
    assert_eq!(sync_json["counts_after"]["stale_references"], 0);
    assert_eq!(sync_json["purity"]["counts"]["error"], 0);

    let assignments = sync_json["wild_assigned"].as_array().expect("assigned");
    let hook_assign = assignments
        .iter()
        .find(|a| a["path"] == "hooks/trigger.py")
        .expect("hooks/trigger.py");
    assert_eq!(hook_assign["feature_id"], "cap-custom-worker");
    assert_eq!(hook_assign["strategy"], "code_graph_affinity");

    let note_assign = assignments
        .iter()
        .find(|a| a["path"] == "py/worker/README.txt")
        .expect("py/worker/README.txt");
    assert_eq!(note_assign["feature_id"], "cap-custom-worker");
    assert_eq!(note_assign["strategy"], "directory_cohesion");

    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&reg_path).expect("saved")).expect("json");
    let worker = saved["features"]
        .as_array()
        .expect("features")
        .iter()
        .find(|f| f["id"] == "cap-custom-worker")
        .expect("cap-custom-worker");
    assert_eq!(worker["title"], "Hand-Curated Async Worker");
    assert_eq!(worker["summary"], "Preserved manual worker description.");
    assert_eq!(
        worker["provenance"]["tests"],
        serde_json::json!(["pytest -q"])
    );
    assert_eq!(
        worker["provenance"]["commits"],
        serde_json::json!(["abc1234"])
    );
}

fn deps_policy_fixture() -> (Project, serde_json::Value) {
    let project = Project::new(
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
                "[package]\nname = \"fx-app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfx-core = { path = \"../core\" }\n",
            ),
            (
                "app/src/main.rs",
                "use fx_core::ok;\nfn main() { let _ = ok(); }\n",
            ),
        ],
    );
    let reg = serde_json::json!({
        "schema_version": 1,
        "initiative_id": "fx",
        "boundary": { "project_name": "fx", "description": "fixture", "included_categories": [], "exclusions": [] },
        "features": [
            { "id": "dom-fx", "title": "FX", "kind": "domain", "summary": "", "files": [], "relations": [] },
            { "id": "cap-app", "title": "App", "kind": "capability", "parent": "dom-fx", "summary": "", "files": ["Cargo.toml", "app/Cargo.toml", "app/src/main.rs", "registry.json"], "relations": [] },
            { "id": "cap-core", "title": "Core", "kind": "capability", "parent": "dom-fx", "summary": "", "files": ["core/Cargo.toml", "core/src/lib.rs"], "relations": [] }
        ]
    });
    write_file(
        &project.0,
        "registry.json",
        &serde_json::to_string_pretty(&reg).expect("json"),
    );
    (project, reg)
}

#[test]
fn check_deps_report_and_enforce_respect_policy_and_expired_waivers() {
    let (project, reg) = deps_policy_fixture();
    let root_s = project.0.to_string_lossy().into_owned();
    let reg_s = project
        .0
        .join("registry.json")
        .to_string_lossy()
        .into_owned();

    let rep = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--deps",
        "report",
        "--json",
    ]);
    assert_eq!(rep.status.code(), Some(0));
    let rep_json: serde_json::Value = serde_json::from_slice(&rep.stdout).expect("rep json");
    assert_eq!(
        rep_json["deps_truth"]["counts"]["by_code"]["under_declared"],
        1
    );

    let enf = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--deps",
        "enforce",
        "--json",
    ]);
    assert_eq!(enf.status.code(), Some(1));

    // Active waiver allows enforce to pass; expired waiver fails enforce.
    let active_policy = serde_json::json!({
        "waivers": [{
            "code": "under_declared",
            "from": "cap-app",
            "to": "cap-core",
            "reason": "migration in progress",
            "until": "2099-12-31"
        }]
    });
    let expired_policy = serde_json::json!({
        "waivers": [{
            "code": "under_declared",
            "from": "cap-app",
            "to": "cap-core",
            "reason": "expired waiver",
            "until": "2020-01-01"
        }]
    });
    write_file(&project.0, "active.json", &active_policy.to_string());
    write_file(&project.0, "expired.json", &expired_policy.to_string());
    // Cover policy files cleanly in cap-app before enforcing coverage + deps.
    let mut updated_reg = reg;
    updated_reg["features"][1]["files"]
        .as_array_mut()
        .expect("files")
        .extend([
            serde_json::json!("active.json"),
            serde_json::json!("expired.json"),
        ]);
    write_file(
        &project.0,
        "registry.json",
        &serde_json::to_string_pretty(&updated_reg).expect("json"),
    );

    let active_s = project.0.join("active.json").to_string_lossy().into_owned();
    let ok = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--deps",
        "enforce",
        "--policy",
        &active_s,
    ]);
    assert_eq!(ok.status.code(), Some(0));

    let exp_s = project
        .0
        .join("expired.json")
        .to_string_lossy()
        .into_owned();
    let bad = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--deps",
        "enforce",
        "--policy",
        &exp_s,
    ]);
    assert_eq!(bad.status.code(), Some(1));
}

#[test]
fn check_purity_reports_all_four_violations_and_enforces_exit_code() {
    let project = Project::new(
        "purity-gates",
        &[
            ("README.md", "# x\n"),
            ("alpha/a.rs", "pub fn a() {}\n"),
            ("beta/b.rs", "pub fn b() {}\n"),
            ("gamma/c.rs", "pub fn c() {}\n"),
            ("docs/guide.md", "# Guide\n"),
        ],
    );
    let reg = serde_json::json!({
        "schema_version": 1,
        "initiative_id": "fx",
        "boundary": { "project_name": "fx", "description": "", "included_categories": [], "exclusions": [] },
        "features": [
            { "id": "dom-fx", "title": "FX", "kind": "domain", "summary": "", "files": ["README.md"], "relations": [] },
            { "id": "cap-misc", "title": "Miscellaneous", "kind": "capability", "parent": "dom-fx", "summary": "", "files": ["alpha/a.rs", "beta/b.rs", "gamma/c.rs", "docs/guide.md", "registry.json"], "relations": [] }
        ]
    });
    write_file(&project.0, "registry.json", &reg.to_string());
    let root_s = project.0.to_string_lossy().into_owned();
    let reg_s = project
        .0
        .join("registry.json")
        .to_string_lossy()
        .into_owned();

    // Clean file coverage, but impure: --purity report exits 0 while --purity enforce exits 1.
    let rep = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--purity",
        "report",
        "--json",
    ]);
    assert_eq!(rep.status.code(), Some(0));
    let rep_json: serde_json::Value = serde_json::from_slice(&rep.stdout).expect("purity json");
    assert_eq!(
        rep_json["purity"]["counts"]["by_code"]["domain_direct_files"],
        1
    );
    assert_eq!(
        rep_json["purity"]["counts"]["by_code"]["catch_all_bucket"],
        1
    );
    assert_eq!(
        rep_json["purity"]["counts"]["by_code"]["unrelated_directory_span"],
        1
    );

    let enf = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--purity",
        "enforce",
        "--json",
    ]);
    assert_eq!(enf.status.code(), Some(1));

    // Wildcard glob in files is caught by glob_catch_all too.
    let mut glob_reg = reg;
    glob_reg["features"][1]["files"] = serde_json::json!(["docs/*.md"]);
    write_file(&project.0, "glob.json", &glob_reg.to_string());
    let glob_s = project.0.join("glob.json").to_string_lossy().into_owned();
    let glob_output = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &glob_s,
        "--purity",
        "report",
        "--json",
    ]);
    let glob_json: serde_json::Value =
        serde_json::from_slice(&glob_output.stdout).expect("glob purity json");
    assert_eq!(
        glob_json["purity"]["counts"]["by_code"]["glob_catch_all"],
        1
    );
}

#[test]
fn scan_snapshot_exports_api_compatible_read_only_payload_atomically() {
    let project = Project::new("scan-snapshot-cli", POLYGLOT_REPO);
    let root_s = project.0.to_string_lossy().into_owned();
    let generated = spawn_features(&["generate", "--root", &root_s, "--apply", "--json"]);
    assert_eq!(
        generated.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let out_dir = Project::new("scan-snapshot-out", &[]);
    let out_file = out_dir.0.join("nested/feature-coverage.json");
    let out_s = out_file.to_string_lossy().into_owned();
    let reg_s = project
        .0
        .join("docs/feature-map/registry.json")
        .to_string_lossy()
        .into_owned();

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
    assert_eq!(
        snap.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&snap.stderr)
    );
    assert!(snap.stdout.is_empty(), "snapshot written to --out cleanly");
    assert!(out_file.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&out_file)
            .expect("stat snapshot")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
    }

    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).expect("read snapshot"))
            .expect("parse snapshot json");
    assert_eq!(payload["root"], root_s);
    assert_eq!(payload["registry_path"], reg_s);
    assert_eq!(payload["registry_writable"], false);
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
            .is_some_and(|features| !features.is_empty())
    );
}

/// The test's own `git <args>` in `dir` (no host configuration) with a
/// fixed clock, so commit times are what the test says: `@<seconds>`,
/// which git reads as seconds since the epoch however small.
fn git_at(dir: &Path, at: i64, args: &[&str]) -> String {
    let date = format!("@{at} +0000");
    let output = spawn_host::test_git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

const LANDINGS_REGISTRY: &str = r#"{
  "schema_version": 1,
  "initiative_id": "custom",
  "boundary": {"project_name": "custom", "description": "fixture",
               "included_categories": ["tracked-source", "docs"], "exclusions": []},
  "features": [
    {"id": "cap-a", "title": "A", "kind": "capability", "parent": null, "summary": "",
     "files": ["crates/a/src/lib.rs", "docs/a.md"], "relations": [], "provenance": {}},
    {"id": "cap-never", "title": "Never", "kind": "capability", "parent": null, "summary": "",
     "files": ["crates/never/src/lib.rs"], "relations": [], "provenance": {}}
  ]
}
"#;

/// `spawn features landings` writes, for every card, the first-parent
/// commits of HEAD that touched its deliverable files (newest first, each
/// with its time and the pull request its subject names), atomically and
/// 0644, or prints it; it refuses a stray argument, a flag without its path
/// and a shallow clone, whose history is cut short.
#[test]
#[allow(clippy::too_many_lines)] // one real-git fixture: bound triple, exact JSON, shallow refusal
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
    let root_s = repo.to_string_lossy().into_owned();

    let out_dir = Project::new("landings-out", &[]);
    let out_file = out_dir.0.join("release/feature-landings.json");
    let out_s = out_file.to_string_lossy().into_owned();
    let written = spawn_features(&["landings", "--root", &root_s, "--out", &out_s]);
    assert_eq!(
        written.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert!(written.stdout.is_empty(), "written to --out, not printed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&out_file)
            .expect("stat landings")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
    }
    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).expect("read landings"))
            .expect("parse landings json");
    // The binding digest is the SHA-256 of the exact registry bytes the
    // command read (the fixture is written verbatim from this constant).
    let registry_sha256 = {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;
        let digest = Sha256::digest(LANDINGS_REGISTRY.as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    };
    assert_eq!(
        payload,
        serde_json::json!({
            "schema_version": 1,
            "head": second,
            "registry_sha256": registry_sha256,
            // cap-a names a code file and a doc: the canonical set keeps the
            // non-doc deliverable only; cap-never has its code file.
            "deliverables": {
                "cap-a": ["crates/a/src/lib.rs"],
                "cap-never": ["crates/never/src/lib.rs"],
            },
            "cards": {
                // The doc-only commit (#11) touched no deliverable file of cap-a.
                "cap-a": [
                    {"sha": second, "at_ms": 3_000_000, "pr": 12},
                    {"sha": init, "at_ms": 1_000_000, "pr": null},
                ],
                "cap-never": [],
            },
        })
    );

    let printed = spawn_features(&["landings", "--root", &root_s]);
    assert_eq!(printed.status.code(), Some(0));
    let printed: serde_json::Value =
        serde_json::from_slice(&printed.stdout).expect("printed landings json");
    assert_eq!(printed, payload, "the same history prints the same file");

    for args in [
        vec!["landings", "--root", root_s.as_str(), "--what"],
        vec!["landings", "--root"],
    ] {
        let refused = spawn_features(&args);
        assert_ne!(refused.status.code(), Some(0), "{args:?}");
        assert!(!refused.stderr.is_empty(), "{args:?} says why");
    }

    let shallow = Project::new("landings-shallow", &[]);
    std::fs::create_dir_all(&shallow.0).expect("mkdir shallow");
    let source = format!("file://{root_s}");
    git_at(
        &shallow.0,
        4_000,
        &["clone", "-q", "--depth", "1", &source, "clone"],
    );
    let clone_s = shallow.0.join("clone").to_string_lossy().into_owned();
    let cut_short = spawn_features(&["landings", "--root", &clone_s]);
    assert_ne!(cut_short.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&cut_short.stderr).contains("shallow"),
        "{}",
        String::from_utf8_lossy(&cut_short.stderr)
    );
}

fn resolve_scenario_script(repo_root: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix("rsi/scenarios/").unwrap_or(trimmed);
    let rel = without_prefix.strip_suffix(".sh").unwrap_or(without_prefix);
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || !Path::new(rel)
            .components()
            .all(|comp| matches!(comp, std::path::Component::Normal(_)))
    {
        return Err(format!("invalid scenario token {raw:?}"));
    }
    let path = repo_root.join("rsi/scenarios").join(format!("{rel}.sh"));
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("missing scenario script {}: {err}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "scenario script {} is not a regular file",
            path.display()
        ));
    }
    Ok(path)
}

fn validate_node_verification(
    repo_root: &Path,
    node: &spawn_core::feature_coverage::FeatureNode,
) -> Result<(), String> {
    use spawn_core::coord::Text;
    use spawn_core::feature_coverage::{FeatureCheck, FeatureKind};

    let Some(spec) = node.verification() else {
        if node.kind == FeatureKind::Domain {
            return Ok(());
        }
        return Err(format!(
            "non-domain feature `{}` lacks a `verification` spec",
            node.id
        ));
    };

    match &spec.check {
        FeatureCheck::Scenario { name } => {
            Text::<200>::new(name)
                .map_err(|err| format!("feature `{}` invalid scenario name: {err}", node.id))?;
            resolve_scenario_script(repo_root, name)
                .map_err(|err| format!("feature `{}` scenario {name:?}: {err}", node.id))?;
        }
        FeatureCheck::Check { name } => {
            if name.trim().is_empty() {
                return Err(format!("feature `{}` check name is empty", node.id));
            }
            Text::<200>::new(name)
                .map_err(|err| format!("feature `{}` invalid check name: {err}", node.id))?;
        }
        FeatureCheck::Test { command } => {
            if command.trim().is_empty() {
                return Err(format!("feature `{}` test command is empty", node.id));
            }
            Text::<200>::new(command)
                .map_err(|err| format!("feature `{}` invalid test command: {err}", node.id))?;
        }
        FeatureCheck::Review {} => {}
    }

    for inv in &spec.invariants {
        let trimmed = inv.trim();
        if !matches!(
            trimmed,
            "leases_respected" | "registry_covers_files" | "base_tests_kept" | "no_build_time_code"
        ) {
            return Err(format!(
                "feature `{}` uses unsupported verification invariant {trimmed:?}",
                node.id
            ));
        }
    }
    Ok(())
}

fn has_defined_descendant(
    id: &str,
    by_id: &std::collections::BTreeMap<&str, &spawn_core::feature_coverage::FeatureNode>,
    children_by_parent: &std::collections::BTreeMap<&str, Vec<&str>>,
) -> bool {
    let mut stack = vec![id];
    let mut visited = std::collections::BTreeSet::new();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        if cur != id
            && let Some(node) = by_id.get(cur)
            && node.verification().is_some()
        {
            return true;
        }
        if let Some(kids) = children_by_parent.get(cur) {
            stack.extend(kids.iter().copied());
        }
    }
    false
}

fn count_undefined_single_truth_nodes(
    registry: &spawn_core::feature_coverage::FeatureRegistry,
) -> usize {
    use spawn_core::feature_coverage::FeatureKind;
    use std::collections::BTreeMap;

    let by_id: BTreeMap<&str, _> = registry
        .features
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for node in &registry.features {
        if let Some(parent) = node.parent.as_deref()
            && by_id.contains_key(parent)
            && parent != node.id
        {
            children_by_parent
                .entry(parent)
                .or_default()
                .push(node.id.as_str());
        }
    }

    registry
        .features
        .iter()
        .filter(|node| {
            if node.kind == FeatureKind::Domain {
                node.verification().is_none()
                    && !has_defined_descendant(&node.id, &by_id, &children_by_parent)
            } else {
                node.verification().is_none()
            }
        })
        .count()
}

/// Permanent CI ratchet: every non-domain feature in `docs/feature-map/registry.json`
/// declares a valid `verification` spec, every `Scenario` check resolves to an
/// existing regular `.sh` file under `rsi/scenarios/`, Single Truth rollup yields
/// zero `undefined` capabilities across all domains and leaves, and the enforced
/// `spawn features check --deps enforce --purity enforce` gate passes cleanly.
#[test]
fn registry_verification_coverage_ratchet_enforces_complete_specs_and_scenarios() {
    use spawn_core::feature_coverage::{FeatureKind, FeatureRegistry, SCHEMA_VERSION};

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let reg_path = repo_root.join("docs/feature-map/registry.json");
    let raw = std::fs::read_to_string(&reg_path).expect("read docs/feature-map/registry.json");
    let registry: FeatureRegistry =
        serde_json::from_str(&raw).expect("parse repository FeatureRegistry");
    assert_eq!(registry.schema_version, SCHEMA_VERSION);

    let domain_count = registry
        .features
        .iter()
        .filter(|node| node.kind == FeatureKind::Domain)
        .count();
    let non_domain_count = registry.features.len().saturating_sub(domain_count);
    assert!(domain_count >= 8, "expected >= 8 domain rollups");
    // Wave 1B folded six historical meta/initiative/slice nodes into real
    // capabilities: 58 - 6 = 52 features, 8 domains -> 44 non-domain.
    assert!(non_domain_count >= 44, "expected >= 44 non-domain features");

    for node in &registry.features {
        validate_node_verification(&repo_root, node)
            .unwrap_or_else(|err| panic!("verification ratchet failure: {err}"));
    }

    let undefined = count_undefined_single_truth_nodes(&registry);
    assert_eq!(
        undefined, 0,
        "all repository features (including {domain_count} domain rollups) must have 0 undefined single_truth nodes"
    );

    let root_s = repo_root.to_string_lossy().into_owned();
    let reg_s = reg_path.to_string_lossy().into_owned();
    let chk = spawn_features(&[
        "check",
        "--root",
        &root_s,
        "--registry",
        &reg_s,
        "--deps",
        "enforce",
        "--purity",
        "enforce",
        "--json",
    ]);
    let chk_err = String::from_utf8_lossy(&chk.stderr);
    let chk_json: serde_json::Value = serde_json::from_slice(&chk.stdout).expect("check json");
    assert_eq!(chk.status.code(), Some(0), "{chk_err}\n{chk_json:#}");
    assert_eq!(chk_json["counts"]["unassociated_wild"], 0);
    assert_eq!(chk_json["counts"]["stale_references"], 0);
    assert_eq!(chk_json["counts"]["orphan_features"], 0);
    assert_eq!(chk_json["counts"]["invalid_relations"], 0);
    assert_eq!(chk_json["deps_enforced_violations"], serde_json::json!([]));
    assert_eq!(chk_json["purity"]["counts"]["error"], 0);
}
