use super::ecma_graph::*;
use super::paths::*;
use super::*;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use spawn_core::feature_deps::*;

use crate::manifest;

#[test]
fn paths_normalize_inside_the_repository_only() {
    assert_eq!(normalize("a/b/../c/./d.rs").as_deref(), Some("a/c/d.rs"));
    assert_eq!(normalize("a/../../x"), None);
    assert_eq!(dir_of("a/b/c.rs"), "a/b");
    assert_eq!(dir_of("c.rs"), "");
    assert_eq!(join("", "x"), "x");
}

#[test]
fn export_lookup_matches_uncached_semantics_and_scales_on_wide_maps() {
    let pkg_text = r##"{
            "name": "@n1/wide",
            "exports": {
                ".": { "custom": "./c.js", "default": "./d.js", "import": "./i.mjs" },
                "./dup": "./first-dup.js",
                "./dup": "./second-dup.js",
                "./w/*": "./wild-first/*.js",
                "./w/*": "./wild-last/*.js",
                "./w/deep/*": "./deep/*.js"
            },
            "imports": {
                "#internal": { "types": "./types.d.ts", "import": "./internal.mjs" },
                "#wild/*": "./priv/*.js"
            }
        }"##;
    let pkg = manifest::read_package_json(pkg_text).expect("package");
    let exports = pkg.exports.as_ref().expect("exports");
    let exports_lookup = ExportLookup::default();
    for key in [".", "./dup", "./w/item", "./w/deep/x", "./w/*", "./missing"] {
        let indexed = exports_lookup.targets(exports, key);
        let oracle = export_targets(exports, key);
        assert_eq!(indexed.as_ref(), oracle.as_slice(), "export key={key}");
    }
    assert_eq!(
        exports_lookup.targets(exports, "./dup").as_ref(),
        ["./second-dup.js"]
    );
    assert_eq!(
        exports_lookup.targets(exports, "./w/item").as_ref(),
        ["./wild-last/item.js"]
    );
    assert_eq!(
        exports_lookup.targets(exports, ".").as_ref(),
        ["./i.mjs", "./d.js", "./c.js"]
    );
    assert!(Rc::ptr_eq(
        &exports_lookup.targets(exports, "./dup"),
        &exports_lookup.targets(exports, "./dup"),
    ));

    let imports = pkg.imports.as_ref().expect("imports");
    let imports_lookup = ExportLookup::default();
    for key in ["#internal", "#wild/util", "#missing"] {
        assert_eq!(
            imports_lookup.targets(imports, key).as_ref(),
            export_targets(imports, key).as_slice(),
            "import key={key}"
        );
    }

    // Non-subpath condition object and string export cases + target cap.
    let cond_only = manifest::read_package_json(
        r#"{ "exports": { "default": "./a.js", "import": "./b.mjs" } }"#,
    )
    .expect("cond_only")
    .exports
    .expect("exports");
    let cond_lookup = ExportLookup::default();
    for key in [".", "./sub"] {
        assert_eq!(
            cond_lookup.targets(&cond_only, key).as_ref(),
            export_targets(&cond_only, key).as_slice()
        );
    }
    let many_conds: Vec<String> = (0..90)
        .map(|i| format!("\"c{i}\": \"./out/{i}.js\""))
        .collect();
    let wide_cond = manifest::read_package_json(&format!(
        "{{ \"exports\": {{ \".\": {{ {} }} }} }}",
        many_conds.join(", ")
    ))
    .expect("wide_cond")
    .exports
    .expect("exports");
    let wide_cond_lookup = ExportLookup::default();
    assert_eq!(
        wide_cond_lookup.targets(&wide_cond, ".").as_ref(),
        export_targets(&wide_cond, ".").as_slice()
    );
    assert_eq!(
        wide_cond_lookup.targets(&wide_cond, ".").len(),
        MAX_EXPORT_TARGETS
    );

    // Scale test: 500 distinct subpaths imported across 500 files plus a wildcard export.
    let mut export_entries: Vec<String> = (0..500)
        .map(|i| {
            format!(
                "\"./m{i}\": {{ \"types\": \"./dist/m{i}.d.ts\", \"default\": \"./src/m{i}.ts\" }}"
            )
        })
        .collect();
    export_entries.push("\"./wild/*\": \"./src/wild/*.ts\"".to_string());
    let wide_pkg_json = format!(
        "{{ \"name\": \"@n1/scale\", \"exports\": {{ {} }} }}",
        export_entries.join(", ")
    );
    let mut sources = BTreeMap::new();
    sources.insert("packages/scale/package.json".to_string(), wide_pkg_json);
    sources.insert(
        "packages/scale/src/wild/extra.ts".to_string(),
        "export const extra = 1;\n".to_string(),
    );
    for i in 0..500 {
        sources.insert(
            format!("packages/scale/src/m{i}.ts"),
            format!("export const v{i} = {i};\n"),
        );
        sources.insert(
            format!("app/use{i}.ts"),
            format!("import {{ v{i} }} from '@n1/scale/m{i}';\nimport '@n1/scale/wild/extra';\n"),
        );
    }
    let inventory: BTreeSet<String> = sources.keys().cloned().collect();
    let started = Instant::now();
    let graph = build_ecma(&inventory, &sources);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "wide export lookup took {:?}",
        started.elapsed()
    );
    assert_eq!(graph.edges.len(), 1000);
    assert!(graph.edges.iter().any(|edge| {
        edge.from == "app/use499.ts"
            && edge.to == "packages/scale/src/m499.ts"
            && edge.kind == EdgeKind::Import
            && edge.line == 1
    }));
    assert!(graph.edges.iter().any(|edge| {
        edge.from == "app/use0.ts"
            && edge.to == "packages/scale/src/wild/extra.ts"
            && edge.kind == EdgeKind::Import
            && edge.line == 2
    }));
}

#[test]
fn deep_tsconfig_extends_tree_reuses_arc_paths_without_cloning() {
    let mut sources = BTreeMap::new();
    let mut base_paths: Vec<String> = (0..200)
        .map(|i| format!("\"@p{i}/*\": [\"src/p{i}/*\"]"))
        .collect();
    base_paths.push("\"@target/*\": [\"src/*\"]".to_string());
    sources.insert(
        "deep/l0/tsconfig.json".to_string(),
        format!(
            "{{ \"compilerOptions\": {{ \"baseUrl\": \".\", \"paths\": {{ {} }} }} }}",
            base_paths.join(", ")
        ),
    );
    for level in 1..=10 {
        sources.insert(
            format!("deep/l{level}/tsconfig.json"),
            format!("{{ \"extends\": \"../l{}/tsconfig.json\" }}\n", level - 1),
        );
    }
    sources.insert(
            "deep/base_override/tsconfig.json".to_string(),
            "{ \"extends\": \"../l10/tsconfig.json\", \"compilerOptions\": { \"baseUrl\": \"alt\" } }\n".to_string(),
        );
    sources.insert(
            "deep/paths_override/tsconfig.json".to_string(),
            "{ \"extends\": \"../l10/tsconfig.json\", \"compilerOptions\": { \"paths\": { \"@custom/*\": [\"lib/*\"] } } }\n".to_string(),
        );
    for mod_idx in 0..5 {
        sources.insert(
            format!("deep/l0/src/mod{mod_idx}.ts"),
            format!("export const m = {mod_idx};\n"),
        );
    }
    sources.insert(
        "deep/base_override/alt/src/mod1.ts".to_string(),
        "export const alt = 1;\n".to_string(),
    );
    sources.insert(
        "deep/l0/lib/entry.ts".to_string(),
        "export const custom = 1;\n".to_string(),
    );
    sources.insert(
        "deep/l10/entry.ts".to_string(),
        "import '@target/mod0';\n".to_string(),
    );
    sources.insert(
        "deep/base_override/entry.ts".to_string(),
        "import '@target/mod1';\n".to_string(),
    );
    sources.insert(
        "deep/paths_override/entry.ts".to_string(),
        "import '@custom/entry';\n".to_string(),
    );
    for pkg in 0..48 {
        sources.insert(
            format!("apps/pkg{pkg}/tsconfig.json"),
            "{ \"extends\": \"../../deep/l10/tsconfig.json\" }\n".to_string(),
        );
        sources.insert(
            format!("apps/pkg{pkg}/main.ts"),
            format!("import '@target/mod{}';\n", pkg % 5),
        );
    }

    let inventory: BTreeSet<String> = sources.keys().cloned().collect();
    let mut inspector = EcmaGraph {
        inventory: &inventory,
        facts: BTreeMap::new(),
        packages: BTreeMap::new(),
        by_name: BTreeMap::new(),
        tsconfigs: BTreeMap::new(),
        edges: BTreeSet::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    inspector.read_manifests(&sources);
    let root_cfg = inspector.tsconfigs.get("deep/l0").expect("root cfg");
    let root_paths = root_cfg.paths.as_ref().expect("root paths");
    for level in 1..=10 {
        let child = inspector
            .tsconfigs
            .get(&format!("deep/l{level}"))
            .expect("chain cfg");
        assert!(
            Arc::ptr_eq(child, root_cfg),
            "pass-through tsconfig deep/l{level} must reuse parent Arc<TsPaths>"
        );
    }
    for pkg in 0..48 {
        let sibling = inspector
            .tsconfigs
            .get(&format!("apps/pkg{pkg}"))
            .expect("sibling cfg");
        assert!(
            Arc::ptr_eq(sibling, root_cfg),
            "sibling apps/pkg{pkg} must reuse Arc<TsPaths>"
        );
    }
    let base_override = inspector
        .tsconfigs
        .get("deep/base_override")
        .expect("base_override");
    assert!(!Arc::ptr_eq(base_override, root_cfg));
    assert_eq!(
        base_override.base_url.as_deref(),
        Some("deep/base_override/alt")
    );
    assert!(Arc::ptr_eq(
        base_override.paths.as_ref().expect("inherited paths"),
        root_paths
    ));
    let paths_override = inspector
        .tsconfigs
        .get("deep/paths_override")
        .expect("paths_override");
    assert!(!Arc::ptr_eq(
        paths_override.paths.as_ref().expect("overridden paths"),
        root_paths
    ));
    assert_eq!(paths_override.paths_dir, "deep/paths_override");

    let started = Instant::now();
    let graph = build_ecma(&inventory, &sources);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "deep tsconfig resolution took {:?}",
        started.elapsed()
    );
    assert_eq!(graph.edges.len(), 51);
    assert!(graph.edges.iter().any(|edge| {
        edge.from == "deep/l10/entry.ts"
            && edge.to == "deep/l0/src/mod0.ts"
            && edge.kind == EdgeKind::Import
            && edge.line == 1
    }));
    assert!(graph.edges.iter().any(|edge| {
        edge.from == "deep/base_override/entry.ts"
            && edge.to == "deep/base_override/alt/src/mod1.ts"
            && edge.kind == EdgeKind::Import
            && edge.line == 1
    }));
    assert!(graph.edges.iter().any(|edge| {
        edge.from == "deep/paths_override/entry.ts"
            && edge.to == "deep/l0/lib/entry.ts"
            && edge.kind == EdgeKind::Import
            && edge.line == 1
    }));
    assert!(graph.edges.iter().any(|edge| {
        edge.from == "apps/pkg47/main.ts"
            && edge.to == "deep/l0/src/mod2.ts"
            && edge.kind == EdgeKind::Import
            && edge.line == 1
    }));
}

const GO_MULTI_PKG_FIXTURE: &[(&str, &str)] = &[
    (
        "libs/common/go.mod",
        "module github.com/acme/common\n\ngo 1.26\n",
    ),
    (
        "libs/common/codec/codec.go",
        "package codec\n\nimport \"crypto/sha256\"\n\nfunc Hash() { _ = sha256.New }\n",
    ),
    (
        "svc/go.mod",
        concat!(
            "module github.com/acme/svc\n\n",
            "go 1.26\n\n",
            "require (\n",
            "    github.com/acme/common v0.0.0\n",
            "    example.com/thirdparty v1.0.0\n",
            ")\n\n",
            "replace github.com/acme/common => ../libs/common\n",
        ),
    ),
    (
        "svc/internal/config/config.go",
        "package config\n\nfunc Port() int { return 8080 }\n",
    ),
    (
        "svc/internal/hub/hub.go",
        concat!(
            "// comment mentioning import \"github.com/acme/svc/internal/missing\"\n",
            "/* block comment\n",
            "   import \"github.com/acme/svc/internal/missing\"\n",
            "*/\n",
            "package hub\n",
            "\n",
            "import (\n",
            "    \"fmt\"\n",
            "    cfg \"github.com/acme/svc/internal/config\"\n",
            "    _ \"github.com/acme/common/codec\"\n",
            "    \"C\"\n",
            ")\n",
            "import dup \"github.com/acme/svc/internal/config\"\n",
            "\n",
            "var decoy = `import \"github.com/acme/svc/internal/missing\"`\n",
            "var decoy2 = \"import \\\"github.com/acme/svc/internal/missing\\\"\"\n",
        ),
    ),
    (
        "svc/internal/hub/helper.go",
        "package hub\n\nfunc Helper() {}\n",
    ),
    (
        "svc/internal/hub/hub_test.go",
        concat!(
            "package hub_test\n",
            "\n",
            "import (\n",
            "    \"testing\"\n",
            "    \"github.com/acme/svc/internal/hub\"\n",
            "    \"github.com/acme/svc/internal/config\"\n",
            ")\n",
        ),
    ),
    (
        "svc/cmd/node/main.go",
        concat!(
            "package main\n",
            "\n",
            "import (\n",
            "    \"github.com/acme/svc/internal/hub\"\n",
            "    \"example.com/thirdparty/pkg\"\n",
            ")\n",
            "\n",
            "func main() {}\n",
        ),
    ),
    (
        "svc/broken/missing.go",
        "package broken\n\nimport \"github.com/acme/svc/internal/does_not_exist\"\n",
    ),
];

#[test]
fn go_multi_package_units_and_file_metadata() {
    let graph = crate::build_from_table(GO_MULTI_PKG_FIXTURE);
    assert_eq!(graph.units.len(), 2);

    let common_unit = graph
        .units
        .iter()
        .find(|u| u.id == "go:github.com/acme/common")
        .expect("common unit");
    assert_eq!(common_unit.kind, UnitKind::GoModule);
    assert_eq!(common_unit.root, "libs/common");
    assert!(common_unit.entry_files.is_empty());
    assert!(common_unit.declared_units.is_empty());

    let svc_unit = graph
        .units
        .iter()
        .find(|u| u.id == "go:github.com/acme/svc")
        .expect("svc unit");
    assert_eq!(svc_unit.kind, UnitKind::GoModule);
    assert_eq!(svc_unit.root, "svc");
    assert_eq!(svc_unit.entry_files, vec!["svc/cmd/node/main.go"]);
    assert_eq!(
        svc_unit.declared_units,
        vec!["go:github.com/acme/common".to_string()]
    );

    let main_info = &graph.files["svc/cmd/node/main.go"];
    assert_eq!(main_info.language, Language::Go);
    assert_eq!(main_info.class, FileClass::Source);
    assert!(main_info.is_entry && main_info.parsed);
    assert_eq!(main_info.unit.as_deref(), Some("go:github.com/acme/svc"));

    let test_info = &graph.files["svc/internal/hub/hub_test.go"];
    assert_eq!(test_info.language, Language::Go);
    assert_eq!(test_info.class, FileClass::Test);
    assert!(!test_info.is_entry && test_info.parsed);
}

#[test]
fn go_multi_package_resolution_replace_tests_and_dedup() {
    let graph = crate::build_from_table(GO_MULTI_PKG_FIXTURE);
    let got_edges: Vec<(&str, &str, EdgeKind, Scope, Precision)> = graph
        .edges
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str(), e.kind, e.scope, e.precision))
        .collect();
    assert_eq!(
        got_edges,
        vec![
            (
                "svc/cmd/node/main.go",
                "svc/internal/hub/helper.go",
                EdgeKind::GoImport,
                Scope::Prod,
                Precision::Package,
            ),
            (
                "svc/cmd/node/main.go",
                "svc/internal/hub/hub.go",
                EdgeKind::GoImport,
                Scope::Prod,
                Precision::Package,
            ),
            (
                "svc/internal/hub/hub.go",
                "libs/common/codec/codec.go",
                EdgeKind::GoImport,
                Scope::Prod,
                Precision::Package,
            ),
            (
                "svc/internal/hub/hub.go",
                "svc/internal/config/config.go",
                EdgeKind::GoImport,
                Scope::Prod,
                Precision::Package,
            ),
            (
                "svc/internal/hub/hub_test.go",
                "svc/internal/config/config.go",
                EdgeKind::GoImport,
                Scope::Test,
                Precision::Package,
            ),
            (
                "svc/internal/hub/hub_test.go",
                "svc/internal/hub/helper.go",
                EdgeKind::GoImport,
                Scope::Test,
                Precision::Package,
            ),
            (
                "svc/internal/hub/hub_test.go",
                "svc/internal/hub/hub.go",
                EdgeKind::GoImport,
                Scope::Test,
                Precision::Package,
            ),
        ]
    );

    // External/stdlib imports: crypto/sha256, fmt, C, testing, example.com/thirdparty/pkg.
    assert_eq!(graph.external_imports, 5);
    assert_eq!(graph.diagnostics.len(), 1);
    assert_eq!(graph.diagnostics[0].code, DiagnosticCode::Unresolved);
    assert_eq!(graph.diagnostics[0].path, "svc/broken/missing.go");
    assert_eq!(graph.diagnostics[0].line, Some(3));
}

#[test]
fn polyglot_rust_python_and_go_merge_deterministically() {
    let graph = crate::build_from_table(&[
        (
            "Cargo.toml",
            "[package]\nname = \"fx-core\"\nversion = \"0.1.0\"\n",
        ),
        ("src/lib.rs", "pub mod sub;\n"),
        ("src/sub.rs", "pub fn ok() {}\n"),
        ("go/go.mod", "module github.com/acme/node\n"),
        (
            "go/cmd/app/main.go",
            "package main\n\nimport \"github.com/acme/node/pkg\"\n\nfunc main() {}\n",
        ),
        ("go/pkg/pkg.go", "package pkg\n\nfunc Hello() {}\n"),
    ]);
    assert!(
        graph
            .units
            .iter()
            .any(|u| u.id == "cargo:fx-core" && u.kind == UnitKind::CargoPackage)
    );
    assert!(
        graph
            .units
            .iter()
            .any(|u| u.id == "go:github.com/acme/node" && u.kind == UnitKind::GoModule)
    );
    assert!(graph.edges.iter().any(|e| {
        e.from == "go/cmd/app/main.go" && e.to == "go/pkg/pkg.go" && e.kind == EdgeKind::GoImport
    }));
    assert!(
        graph
            .edges
            .iter()
            .any(|e| { e.from == "src/lib.rs" && e.to == "src/sub.rs" && e.kind == EdgeKind::Mod })
    );
}
