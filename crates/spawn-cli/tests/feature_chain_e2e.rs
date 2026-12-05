//! End-to-end binary test exercising `spawn features plan-waves --json` on a
//! real multi-crate Cargo workspace with test-only dependency edges.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spawn-feature-chain-e2e-{tag}-{}-{nanos:x}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp workspace");
        Self(dir)
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, contents).expect("write fixture file");
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_demo_workspace(ws: &TempWorkspace) {
    ws.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\n\n[dev-dependencies]\ndemo-app = { path = \"../app\" }\n",
    );
    ws.write(
        "crates/core/src/lib.rs",
        "mod unit_tests;\npub fn core_fn() -> u32 {\n    1\n}\n",
    );
    ws.write(
        "crates/core/src/unit_tests.rs",
        "use demo_app::app_fn;\npub fn helper() -> u32 {\n    app_fn()\n}\n",
    );
    ws.write(
        "crates/core/tests/it.rs",
        "use demo_app::app_fn;\n#[test]\nfn it_checks() {\n    assert_eq!(app_fn(), 2);\n}\n",
    );
    ws.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"demo-app\"\nversion = \"0.1.0\"\n\n[dependencies]\ndemo-core = { path = \"../core\" }\n",
    );
    ws.write(
        "crates/app/src/lib.rs",
        "pub fn app_fn() -> u32 {\n    demo_core::core_fn() + 1\n}\n",
    );
    let registry = json!({
        "schema_version": 1,
        "initiative_id": "e2e-waves",
        "boundary": {
            "project_name": "DemoWorkspace",
            "description": "Production-only wave scheduling E2E",
            "included_categories": ["src"],
            "exclusions": [{
                "id": "target-build-output",
                "pattern": "target/**",
                "category": "build-artifact",
                "reason": "Cargo build output"
            }]
        },
        "features": [
            {
                "id": "feat-core",
                "title": "Core library",
                "kind": "capability",
                "summary": "Core library capability",
                "files": ["crates/core/src/lib.rs", "crates/core/src/unit_tests.rs"],
                "relations": [],
                "provenance": {}
            },
            {
                "id": "feat-app",
                "title": "Application",
                "kind": "capability",
                "summary": "Application capability",
                "files": ["crates/app/src/lib.rs"],
                "relations": [],
                "provenance": {}
            }
        ]
    });
    ws.write(
        "docs/feature-map/registry.json",
        &serde_json::to_string_pretty(&registry).expect("serialize registry"),
    );
}

#[test]
fn cli_plan_waves_excludes_test_only_cycle_and_orders_production_waves() {
    let ws = TempWorkspace::new("prod-waves");
    write_demo_workspace(&ws);

    let output = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["features", "plan-waves", "--root"])
        .arg(&ws.0)
        .arg("--registry")
        .arg(ws.0.join("docs/feature-map/registry.json"))
        .arg("--json")
        .env_clear()
        .output()
        .expect("run spawn features plan-waves");
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_slice(&output.stdout).expect("stdout json");
    assert_eq!(body["project"], "DemoWorkspace");
    assert_eq!(body["feature_count"], 2);
    assert!(
        body["excluded_test_edges"].as_u64().unwrap_or(0) >= 2,
        "expected test-only edges to be excluded: {body}"
    );
    assert_eq!(body["cycle_nodes"], json!([]));
    assert_eq!(
        body["production_edges"],
        json!([{
            "from": "feat-app",
            "to": "feat-core",
            "file_edges": 1
        }])
    );
    assert_eq!(body["waves"], json!([["feat-core"], ["feat-app"]]));
    assert_eq!(body["dag_wave_count"], 3);
    assert_eq!(body["dag_critical_path_len"], 3);
}
