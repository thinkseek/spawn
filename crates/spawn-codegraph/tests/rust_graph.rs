//! Polyglot black-box contract matrix for `spawn-codegraph`: Rust, JS/TS,
//! Python, Go, manifests, barrels/re-exports, scope classification, parser
//! safety budgets, and cross-order determinism.

use std::collections::BTreeSet;

use spawn_codegraph::{build_from_table, wants};
use spawn_core::feature_deps::{CodeGraph, DiagnosticCode, EdgeKind, Scope};

fn edges_of(g: &CodeGraph) -> BTreeSet<(&str, &str, EdgeKind, Scope)> {
    g.edges
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str(), e.kind, e.scope))
        .collect()
}

fn has_edge(g: &CodeGraph, from: &str, to: &str) -> bool {
    g.edges.iter().any(|e| e.from == from && e.to == to)
}

#[test]
fn wants_filter_and_polyglot_determinism_contract() {
    for accept in [
        "Cargo.toml",
        "crates/a/src/lib.rs",
        "web/package.json",
        "web/tsconfig.json",
        "web/src/app.tsx",
        "web/src/util.mjs",
        "pyproject.toml",
        "pkg/mod.py",
        "pkg/mod.pyi",
        "go.mod",
        "cmd/main.go",
    ] {
        assert!(wants(accept), "should want {accept}");
    }
    for reject in [
        "README.md",
        "web/styles.css",
        "deploy/run.sh",
        "data/file.json",
        "notes.txt",
    ] {
        assert!(!wants(reject), "should skip {reject}");
    }

    let poly: &[(&str, &str)] = &[
        ("Cargo.toml", "[workspace]\nmembers=[\"core\",\"app\"]\n"),
        (
            "core/Cargo.toml",
            "[package]\nname=\"fx-core\"\nversion=\"0.1.0\"\n",
        ),
        ("core/src/lib.rs", "pub mod m;\npub use m::Item;\n"),
        ("core/src/m.rs", "pub struct Item;\n"),
        (
            "app/Cargo.toml",
            "[package]\nname=\"fx-app\"\nversion=\"0.1.0\"\n[dependencies]\nfx-core={path=\"../core\"}\n",
        ),
        (
            "app/src/main.rs",
            "use fx_core::Item;\nfn main(){let _:Item=Item;}\n",
        ),
        ("web/package.json", r#"{"name":"web","type":"module"}"#),
        (
            "web/src/a.ts",
            "import { x } from './b.js';\nexport const y = x;\n",
        ),
        ("web/src/b.ts", "export const x = 1;\n"),
        (
            "py/pyproject.toml",
            "[project]\nname=\"py\"\nversion=\"0.1.0\"\n",
        ),
        ("py/pkg/__init__.py", "from .core import run\n"),
        ("py/pkg/core.py", "def run(): return 1\n"),
        ("py/app.py", "from pkg import run\n"),
        ("go/go.mod", "module example.com/m\n\ngo 1.24\n"),
        ("go/pkg/p.go", "package pkg\nfunc F() {}\n"),
        (
            "go/cmd/main.go",
            "package main\nimport \"example.com/m/pkg\"\nfunc main() { pkg.F() }\n",
        ),
    ];
    let g1 = build_from_table(poly);
    let mut rev = poly.to_vec();
    rev.reverse();
    let g2 = build_from_table(&rev);
    assert_eq!(
        serde_json::to_vec(&g1).unwrap(),
        serde_json::to_vec(&g2).unwrap()
    );
    for (from, to) in [
        ("app/src/main.rs", "core/src/m.rs"),
        ("web/src/a.ts", "web/src/b.ts"),
        ("py/app.py", "py/pkg/core.py"),
        ("go/cmd/main.go", "go/pkg/p.go"),
    ] {
        assert!(has_edge(&g1, from, to));
    }
}

#[test]
fn rust_modules_reexports_macros_scopes_and_parser_safety() {
    let table: &[(&str, &str)] = &[
        ("Cargo.toml", "[workspace]\nmembers=[\"lib\",\"bin\"]\n"),
        (
            "lib/Cargo.toml",
            "[package]\nname=\"fx-lib\"\nversion=\"0.1.0\"\n[dev-dependencies]\nfake=\"1\"\n",
        ),
        (
            "lib/src/lib.rs",
            "#[path=\"impls/real.rs\"]\nmod alias;\npub mod sub;\npub mod helper;\npub use sub::Item;\nconst D: &str = include_str!(\"data.txt\");\n",
        ),
        ("lib/src/impls/real.rs", "pub fn f() {}\n"),
        (
            "lib/src/sub.rs",
            "pub struct Item;\n#[cfg(test)]\nmod t { use crate::helper::h; fn x(){h();} }\n",
        ),
        ("lib/src/helper.rs", "pub fn h() {}\n"),
        ("lib/src/data.txt", "hello"),
        ("lib/src/orphan.rs", "pub fn unused() {}\n"),
        (
            "bin/Cargo.toml",
            "[package]\nname=\"fx-bin\"\nversion=\"0.1.0\"\n[dependencies]\nfx-lib={path=\"../lib\"}\n",
        ),
        (
            "bin/src/main.rs",
            "use fx_lib::Item;\nmacro_rules! call { ($e:expr) => { $e }; }\nfn main() { let _ = call!(fx_lib::sub::Item); let _: Item = Item; }\n",
        ),
        (
            "bin/tests/it.rs",
            "use fx_lib::Item;\n#[test]\nfn ok() { let _ = Item; }\n",
        ),
    ];
    let g = build_from_table(table);
    let edges = edges_of(&g);
    for expected in [
        (
            "lib/src/lib.rs",
            "lib/src/impls/real.rs",
            EdgeKind::Mod,
            Scope::Prod,
        ),
        (
            "lib/src/lib.rs",
            "lib/src/data.txt",
            EdgeKind::Include,
            Scope::Prod,
        ),
        (
            "lib/src/sub.rs",
            "lib/src/helper.rs",
            EdgeKind::Use,
            Scope::Test,
        ),
        (
            "bin/src/main.rs",
            "lib/src/sub.rs",
            EdgeKind::Use,
            Scope::Prod,
        ),
        (
            "bin/tests/it.rs",
            "lib/src/sub.rs",
            EdgeKind::Use,
            Scope::Test,
        ),
    ] {
        assert!(edges.contains(&expected));
    }
    assert!(g.diagnostics.iter().any(|d| d.path == "lib/src/orphan.rs"));
    assert!(
        g.units
            .iter()
            .all(|u| !u.declared_units.iter().any(|d| d == "fake"))
    );

    let deep = format!("fn f() {{ {} }}", "(".repeat(300) + &")".repeat(300));
    let gd = build_from_table(&[
        ("Cargo.toml", "[package]\nname=\"d\"\nversion=\"0.1.0\"\n"),
        ("src/lib.rs", &deep),
    ]);
    assert!(gd.diagnostics.iter().any(|d| d.path == "src/lib.rs"));
}

#[test]
fn oversized_toml_dotted_keys_and_inline_tables_are_bounded() {
    let dotted = "a.".repeat(20_000) + "a";
    let cases = [
        format!("[{dotted}]\nx = 1\n"),
        format!("[package]\nname = \"deep\"\n{dotted} = 1\n"),
        format!(
            "[package]\nname = \"inline\"\nx = {}1{}\n",
            "{ a = ".repeat(20_000),
            " }".repeat(20_000)
        ),
    ];
    for (idx, body) in cases.iter().enumerate() {
        let path = format!("p{idx}/Cargo.toml");
        let graph = build_from_table(&[(&path, body.as_str())]);
        assert!(
            graph
                .diagnostics
                .iter()
                .any(|d| d.path == path && d.code == DiagnosticCode::ManifestUnsupported),
            "case {idx}: {:?}",
            graph.diagnostics
        );
    }
}

#[test]
fn ecma_tsconfig_exports_barrels_assets_and_lexer_safety() {
    let table: &[(&str, &str)] = &[
        (
            "package.json",
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        ),
        (
            "tsconfig.base.json",
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@ui/*":["packages/ui/src/*"]}}}"#,
        ),
        ("tsconfig.json", r#"{"extends":"./tsconfig.base.json"}"#),
        (
            "packages/ui/package.json",
            r#"{"name":"@acme/ui","exports":{".":{"import":"./src/index.ts"}}}"#,
        ),
        (
            "packages/ui/src/index.ts",
            "export { Button } from './button.js';\n",
        ),
        (
            "packages/ui/src/button.ts",
            "import './btn.css';\nexport const Button = () => /'not a string'/;\n",
        ),
        ("packages/ui/src/btn.css", ".b{}"),
        ("packages/app/package.json", r#"{"name":"@acme/app"}"#),
        (
            "packages/app/src/app.ts",
            "import { Button } from '@acme/ui';\nimport type { Button as B } from '@ui/button';\n// import './fake.ts'\nconst s = \"import './fake2.ts'\";\nconst dyn = import(name);\nexport { Button, s, dyn };\n",
        ),
        (
            "packages/app/src/app.test.ts",
            "import { Button } from '@ui/button';\nexport { Button };\n",
        ),
    ];
    let g = build_from_table(table);
    assert!(has_edge(
        &g,
        "packages/app/src/app.ts",
        "packages/ui/src/button.ts"
    ));
    assert!(has_edge(
        &g,
        "packages/ui/src/button.ts",
        "packages/ui/src/btn.css"
    ));
    assert!(
        g.edges
            .iter()
            .any(|e| e.from == "packages/app/src/app.test.ts" && e.scope == Scope::Test)
    );
    assert!(!has_edge(
        &g,
        "packages/app/src/app.ts",
        "packages/app/src/fake.ts"
    ));
    assert!(
        g.diagnostics
            .iter()
            .any(|d| d.path == "packages/app/src/app.ts")
    );

    let bad = format!("const x = {};", "[".repeat(400) + &"]".repeat(400));
    let _ = build_from_table(&[("package.json", "{}"), ("src/a.js", &bad)]);
}

#[test]
fn python_barrels_pyproject_stubs_importlib_and_cycles() {
    let table: &[(&str, &str)] = &[
        (
            "pyproject.toml",
            "[project]\nname=\"demo\"\nversion=\"0.1.0\"\n[tool.setuptools.packages.find]\nwhere=[\"src\"]\n",
        ),
        ("src/demo/__init__.py", "from .api import solve\n"),
        (
            "src/demo/api.py",
            "from typing import TYPE_CHECKING\nimport importlib\nif TYPE_CHECKING:\n    from .types import Row\n# from .ignored import nope\ns = f\"from .ignored import nope\"\nm = importlib.import_module('.helper', __package__)\ndyn = importlib.import_module(name)\ndef solve(): return m\n",
        ),
        ("src/demo/helper.py", "X = 1\n"),
        ("src/demo/types.pyi", "class Row: ...\n"),
        ("src/demo/cyc_a/__init__.py", "from ..cyc_b import X\n"),
        ("src/demo/cyc_b/__init__.py", "from ..cyc_a import X\n"),
        (
            "tests/test_api.py",
            "from demo import solve\nfrom demo.cyc_a import X\n",
        ),
    ];
    let g = build_from_table(table);
    assert!(has_edge(&g, "tests/test_api.py", "src/demo/api.py"));
    assert!(has_edge(&g, "src/demo/api.py", "src/demo/helper.py"));
    assert!(has_edge(&g, "src/demo/api.py", "src/demo/types.pyi"));
    assert!(
        g.edges
            .iter()
            .any(|e| e.from == "tests/test_api.py" && e.scope == Scope::Test)
    );
    assert!(g.diagnostics.iter().any(|d| d.path == "src/demo/api.py"));
    assert!(
        has_edge(&g, "tests/test_api.py", "src/demo/cyc_a/__init__.py")
            || !g.diagnostics.is_empty()
    );
}

#[test]
fn toml_parser_caps_nesting_depth_without_overflow() {
    let deep = format!("bad = {}\n", "[".repeat(200_000));
    let g = build_from_table(&[("Cargo.toml", &deep)]);
    assert!(g.diagnostics.iter().any(|d| {
        d.path == "Cargo.toml"
            && d.code == DiagnosticCode::ManifestUnsupported
            && d.message.contains("nest past")
    }));
    let deep_py = format!("[project]\ndependencies = {}\n", "[".repeat(200_000));
    let gp = build_from_table(&[("pyproject.toml", &deep_py)]);
    assert!(
        gp.diagnostics
            .iter()
            .any(|d| d.path == "pyproject.toml" && d.code == DiagnosticCode::ManifestUnsupported)
    );
}

#[test]
fn python_relative_import_rejects_climbing_past_top_level_package() {
    let table: &[(&str, &str)] = &[
        (
            "pyproject.toml",
            "[project]\nname=\"demo\"\nversion=\"0.1.0\"\n",
        ),
        ("src/demo/__init__.py", ""),
        ("src/demo/a.py", "from ... import x\nfrom .. import y\n"),
        ("x.py", "V = 1\n"),
        ("y.py", "W = 2\n"),
        ("src/y.py", "W = 3\n"),
    ];
    let g = build_from_table(table);
    assert!(!has_edge(&g, "src/demo/a.py", "x.py"));
    assert!(!has_edge(&g, "src/demo/a.py", "y.py"));
    assert!(!has_edge(&g, "src/demo/a.py", "src/y.py"));
    assert!(g.diagnostics.iter().any(|d| {
        d.path == "src/demo/a.py"
            && d.code == DiagnosticCode::Unresolved
            && d.message.contains("climbs past package root")
    }));
}

#[test]
fn ecma_slash_after_postfix_operators_stays_division() {
    let table: &[(&str, &str)] = &[
        ("package.json", r#"{"name":"r"}"#),
        (
            "src/a.ts",
            "const x = 1;\nexport const n = x++ / 2; import z from './z';\nexport { z };\n",
        ),
        (
            "src/b.ts",
            "const x = 1;\nexport const n = x-- / 2; import q from './q';\nexport { q };\n",
        ),
        (
            "src/c.ts",
            "export const n = (globalThis as any)! / 2; import w from './w';\nexport { w };\n",
        ),
        ("src/z.ts", "export default 1;\n"),
        ("src/q.ts", "export default 1;\n"),
        ("src/w.ts", "export default 1;\n"),
    ];
    let g = build_from_table(table);
    assert!(has_edge(&g, "src/a.ts", "src/z.ts"));
    assert!(has_edge(&g, "src/b.ts", "src/q.ts"));
    assert!(has_edge(&g, "src/c.ts", "src/w.ts"));
}

#[test]
fn tsconfig_catch_all_paths_missing_bare_import_is_unresolved() {
    let table: &[(&str, &str)] = &[
        ("package.json", r#"{"name":"root"}"#),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":".","paths":{"*":["src/*"]}}}"#,
        ),
        (
            "src/a.ts",
            "import missing from 'no-such-pkg';\nexport { missing };\n",
        ),
    ];
    let g = build_from_table(table);
    assert!(g.diagnostics.iter().any(|d| {
        d.path == "src/a.ts"
            && d.code == DiagnosticCode::Unresolved
            && d.message.contains("no-such-pkg")
    }));
    assert_eq!(g.external_imports, 0);
}

#[test]
fn rust_inline_cfg_test_module_sees_dev_dependencies() {
    let table: &[(&str, &str)] = &[
        ("Cargo.toml", "[workspace]\nmembers=[\"lib\",\"devtool\"]\n"),
        (
            "devtool/Cargo.toml",
            "[package]\nname=\"fx-devtool\"\nversion=\"0.1.0\"\n",
        ),
        ("devtool/src/lib.rs", "pub struct Fixture;\n"),
        (
            "lib/Cargo.toml",
            "[package]\nname=\"fx-lib\"\nversion=\"0.1.0\"\n[dev-dependencies]\nfx-devtool={path=\"../devtool\"}\n",
        ),
        (
            "lib/src/lib.rs",
            "pub fn f() {}\n#[cfg(test)]\nmod tests {\n    use fx_devtool::Fixture;\n    #[test]\n    fn t() { let _: Fixture; }\n}\n",
        ),
    ];
    let g = build_from_table(table);
    let edges = edges_of(&g);
    assert!(edges.contains(&(
        "lib/src/lib.rs",
        "devtool/src/lib.rs",
        EdgeKind::Use,
        Scope::Test,
    )));
}

#[test]
fn rust_workspace_dependencies_are_keyed_by_workspace_root() {
    let table: &[(&str, &str)] = &[
        (
            "ws1/Cargo.toml",
            "[workspace]\nmembers=[\"app\",\"one\"]\n[workspace.dependencies]\ncommon={package=\"ws-one\"}\n",
        ),
        (
            "ws1/one/Cargo.toml",
            "[package]\nname=\"ws-one\"\nversion=\"0.1.0\"\n",
        ),
        ("ws1/one/src/lib.rs", "pub struct Thing;\n"),
        (
            "ws1/app/Cargo.toml",
            "[package]\nname=\"ws1-app\"\nversion=\"0.1.0\"\n[dependencies]\ncommon={workspace=true}\n",
        ),
        ("ws1/app/src/lib.rs", "pub use common::Thing;\n"),
        (
            "ws2/Cargo.toml",
            "[workspace]\nmembers=[\"app\",\"two\"]\n[workspace.dependencies]\ncommon={package=\"ws-two\"}\n",
        ),
        (
            "ws2/two/Cargo.toml",
            "[package]\nname=\"ws-two\"\nversion=\"0.1.0\"\n",
        ),
        ("ws2/two/src/lib.rs", "pub struct Thing;\n"),
        (
            "ws2/app/Cargo.toml",
            "[package]\nname=\"ws2-app\"\nversion=\"0.1.0\"\n[dependencies]\ncommon={workspace=true}\n",
        ),
        ("ws2/app/src/lib.rs", "pub use common::Thing;\n"),
    ];
    let g = build_from_table(table);
    assert!(has_edge(&g, "ws1/app/src/lib.rs", "ws1/one/src/lib.rs"));
    assert!(has_edge(&g, "ws2/app/src/lib.rs", "ws2/two/src/lib.rs"));
    assert!(!has_edge(&g, "ws1/app/src/lib.rs", "ws2/two/src/lib.rs"));
    assert!(!has_edge(&g, "ws2/app/src/lib.rs", "ws1/one/src/lib.rs"));
}

#[test]
fn python_comparison_equality_does_not_export_identifier() {
    let facts = spawn_codegraph::python::parse("x == y\n").unwrap();
    assert!(facts.exports.is_empty());
    assert!(facts.imports.is_empty());
    let facts = spawn_codegraph::python::parse("x = y\n").unwrap();
    assert!(facts.exports.contains("x"));
    let facts = spawn_codegraph::python::parse("x != y\n").unwrap();
    assert!(facts.exports.is_empty());
}
