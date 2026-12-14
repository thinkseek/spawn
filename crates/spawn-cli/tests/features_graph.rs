//! Black-box `spawn features graph` tests: byte-identical determinism across runs
//! (Rust + TypeScript/JS polyglot) and unknown `--feature` failure.

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Project(PathBuf);
impl Project {
    fn new(name: &str, table: &[(&str, &str)]) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "spawn-features-graph-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        for (path, text) in table {
            let f = root.join(path);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        }
        Self(root)
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn graph(root: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["features", "graph", "--root"])
        .arg(root)
        .arg("--registry")
        .arg(root.join("registry.json"))
        .args(extra)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .expect("run spawn")
}

#[test]
fn graph_json_determinism_and_unknown_feature_contract() {
    let rust_reg = r#"{"schema_version":1,"initiative_id":"fx","boundary":{"project_name":"fx","description":"f","included_categories":[],"exclusions":[]},"features":[{"id":"dom-fx","title":"fx","kind":"domain","summary":""},{"id":"cap-app","title":"app","kind":"capability","parent":"dom-fx","summary":"","files":["app/Cargo.toml","app/src/main.rs"]},{"id":"cap-core","title":"core","kind":"capability","parent":"dom-fx","summary":"","files":["core/Cargo.toml","core/src/lib.rs","core/src/util.rs"]}]}"#;
    let rust_proj = Project::new(
        "rust",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\"]\n"),
            (
                "core/Cargo.toml",
                "[package]\nname = \"fx-core\"\nversion = \"0.1.0\"\n",
            ),
            ("core/src/lib.rs", "pub mod util;\npub use util::clamp;\n"),
            ("core/src/util.rs", "pub fn clamp(x: i32) -> i32 { x }\n"),
            (
                "app/Cargo.toml",
                "[package]\nname = \"fx-app\"\nversion = \"0.1.0\"\n[dependencies]\nfx-core = { path = \"../core\" }\n",
            ),
            (
                "app/src/main.rs",
                "use fx_core::clamp;\nfn main() { println!(\"{}\", fx_core::util::clamp(clamp(1))); }\n",
            ),
            ("registry.json", rust_reg),
        ],
    );
    let (r1, r2) = (
        graph(&rust_proj.0, &["--json"]),
        graph(&rust_proj.0, &["--json"]),
    );
    assert_eq!(
        (r1.status.code(), r2.status.code(), &r1.stdout),
        (Some(0), Some(0), &r2.stdout)
    );
    let rp: serde_json::Value = serde_json::from_slice(&r1.stdout).unwrap();
    assert_eq!(rp["truth"]["counts"]["by_code"]["under_declared"], 1);

    let unk = graph(&rust_proj.0, &["--feature", "no-such-feature"]);
    assert_eq!((unk.status.code(), unk.stdout.is_empty()), (Some(1), true));
    assert!(
        String::from_utf8_lossy(&unk.stderr)
            .starts_with("spawn: --feature \"no-such-feature\" names no feature")
    );
}

#[test]
fn graph_polyglot_rust_ts_file_level_contract() {
    let poly_reg = r#"{"schema_version":1,"initiative_id":"fx","boundary":{"project_name":"fx","description":"f","included_categories":[],"exclusions":[]},"features":[{"id":"dom-fx","title":"fx","kind":"domain","summary":"","files":["Cargo.toml","src/lib.rs","src/util.rs","registry.json"]},{"id":"cap-web","title":"web","kind":"capability","parent":"dom-fx","summary":"","files":["web/package.json","web/tsconfig.json","web/src/main.ts","web/src/view.tsx","web/src/main.css","web/test/view.test.ts"]}]}"#;
    let poly = Project::new(
        "polyglot",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"fx-poly\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub mod util;\n"),
            ("src/util.rs", "pub fn f() {}\n"),
            (
                "web/package.json",
                "{ \"name\": \"fx-web\", \"type\": \"module\", \"main\": \"./src/main.ts\" }\n",
            ),
            (
                "web/tsconfig.json",
                "{\n  // aliases\n  \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"src/*\"] }, },\n}\n",
            ),
            (
                "web/src/main.ts",
                "import { view } from '@/view.js';\nimport './main.css';\nimport React from 'react';\nconst lazy = () => import(name);\nexport const main = view;\n",
            ),
            ("web/src/view.tsx", "export function view() {}\n"),
            ("web/src/main.css", "body {}\n"),
            (
                "web/test/view.test.ts",
                "import { view } from '../src/view';\n",
            ),
            ("registry.json", poly_reg),
        ],
    );
    let (p1, p2) = (
        graph(&poly.0, &["--level", "file", "--json"]),
        graph(&poly.0, &["--level", "file", "--json"]),
    );
    assert_eq!(
        (p1.status.code(), p2.status.code(), &p1.stdout),
        (Some(0), Some(0), &p2.stdout)
    );
    let pp: serde_json::Value = serde_json::from_slice(&p1.stdout).unwrap();
    let s = &pp["graph"];
    assert_eq!(
        (
            &s["languages"]["rust"]["files"],
            &s["languages"]["typescript"]["files"],
            &s["languages"]["typescript"]["edges"],
            &s["by_kind"]["asset"],
            &s["external_imports"],
            &s["diagnostic_counts"]["dynamic_unresolved"]
        ),
        (
            &serde_json::json!(2),
            &serde_json::json!(3),
            &serde_json::json!(3),
            &serde_json::json!(1),
            &serde_json::json!(1),
            &serde_json::json!(1)
        )
    );
    let units: Vec<&str> = s["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u["id"].as_str())
        .collect();
    assert_eq!(units, vec!["cargo:fx-poly", "npm:fx-web"]);
    let web_edges: Vec<(String, &str, &str)> = pp["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["from"].as_str().unwrap_or("").starts_with("web/"))
        .map(|e| {
            (
                format!("{}:{}", e["from"].as_str().unwrap(), e["line"]),
                e["to"].as_str().unwrap(),
                e["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        web_edges,
        vec![
            ("web/src/main.ts:2".into(), "web/src/main.css", "asset"),
            ("web/src/main.ts:1".into(), "web/src/view.tsx", "import"),
            (
                "web/test/view.test.ts:1".into(),
                "web/src/view.tsx",
                "import"
            ),
        ]
    );
}
