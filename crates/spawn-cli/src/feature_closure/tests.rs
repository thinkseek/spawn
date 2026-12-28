use super::*;
use crate::test_scratch::TestScratch;
use spawn_core::feature_coverage::{
    BoundaryPolicy, FeatureCheck, FeatureKind, FeatureProvenance, FeatureVerificationSpec,
};
use spawn_core::feature_deps::{EdgeKind, FileClass, FileEdge, FileInfo, Language, Precision};

fn wf(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    fs::write(p, body).expect("write");
}

fn info(class: FileClass) -> FileInfo {
    FileInfo {
        language: Language::Rust,
        unit: None,
        class,
        parsed: true,
    }
}

fn edge(from: &str, to: &str, kind: EdgeKind, scope: Scope) -> FileEdge {
    FileEdge {
        from: from.into(),
        to: to.into(),
        kind,
        scope,
        line: 1,
        via: None,
        precision: Precision::Item,
    }
}

fn mk_reg(features: Vec<FeatureNode>) -> FeatureRegistry {
    FeatureRegistry {
        schema_version: 1,
        initiative_id: "i".into(),
        boundary: BoundaryPolicy::default_generic_boundary("test"),
        intent: Vec::new(),
        features,
    }
}

fn with_verification(node: FeatureNode, spec: FeatureVerificationSpec) -> FeatureNode {
    let mut wire = serde_json::to_value(node).expect("feature node");
    wire["verification"] = serde_json::to_value(spec).expect("feature verification");
    serde_json::from_value(wire).expect("feature node with verification")
}

fn set_verification(node: &mut FeatureNode, spec: FeatureVerificationSpec) {
    *node = with_verification(node.clone(), spec);
}

fn mk_node(id: &str, files: &[&str], check: FeatureCheck) -> FeatureNode {
    with_verification(
        FeatureNode {
            id: id.into(),
            title: id.into(),
            kind: FeatureKind::Capability,
            parent: None,
            summary: String::new(),
            status_note: None,
            files: files.iter().map(|s| (*s).to_string()).collect(),
            relations: Vec::new(),
            provenance: FeatureProvenance::default(),
        },
        FeatureVerificationSpec {
            check,
            invariants: Vec::new(),
        },
    )
}

#[test]
fn input_digest_tracks_closure_txt_fixtures_and_ignores_prose_and_unrelated() {
    let tmp = TestScratch::new("feature-closure", "sensitivity");
    let root = &tmp.0;
    for (p, b) in [
        ("crates/a/src/a.rs", "fn a(){}"),
        ("crates/dep/src/s.rs", "fn s(){}"),
        ("src/o.rs", "fn o(){}"),
        ("docs/n.md", "v1"),
        ("docs/data.json", r#"{"v":1}"#),
        ("crates/p/testdata/vec.txt", "vec-1"),
    ] {
        wf(root, p, b);
    }
    let mut reg = mk_reg(vec![mk_node(
        "cap-a",
        &[
            "crates/a/src/a.rs",
            "docs/n.md",
            "docs/data.json",
            "crates/p/testdata/vec.txt",
        ],
        FeatureCheck::Test {
            command: "cargo test -p a".into(),
        },
    )]);
    let graph = CodeGraph {
        units: Vec::new(),
        edges: vec![edge(
            "crates/a/src/a.rs",
            "crates/dep/src/s.rs",
            EdgeKind::Use,
            Scope::Prod,
        )],
        files: ["crates/a/src/a.rs", "crates/dep/src/s.rs", "src/o.rs"]
            .into_iter()
            .map(|p| (p.into(), info(FileClass::Source)))
            .collect(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    assert_eq!(
        compute_feature_input_digests(root, &reg, &graph).expect("det"),
        d0
    );
    wf(root, "src/o.rs", "changed");
    wf(root, "docs/n.md", "v2");
    assert_eq!(
        compute_feature_input_digests(root, &reg, &graph).expect("inv"),
        d0
    );
    wf(root, "docs/data.json", r#"{"v":2}"#);
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("json"),
        d0
    );
    wf(root, "docs/data.json", r#"{"v":1}"#);
    wf(root, "crates/p/testdata/vec.txt", "vec-2");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("txt"),
        d0
    );
    wf(root, "crates/p/testdata/vec.txt", "vec-1");
    wf(root, "crates/dep/src/s.rs", "fn s(){let _=1;}");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("dep"),
        d0
    );
    wf(root, "crates/dep/src/s.rs", "fn s(){}");
    set_verification(
        &mut reg.features[0],
        FeatureVerificationSpec {
            check: FeatureCheck::Test {
                command: "cargo test -p a --all-features".into(),
            },
            invariants: Vec::new(),
        },
    );
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("chk"),
        d0
    );
}

#[test]
fn b1_package_wide_and_explicit_test_targets_are_seeded() {
    let tmp = TestScratch::new("feature-closure", "b1");
    let root = &tmp.0;
    for (p, b) in [
        ("crates/foo/src/lib.rs", "pub fn f(){}"),
        ("crates/foo/tests/bar.rs", "fn bar(){}"),
        ("crates/foo/tests/other.rs", "fn other(){}"),
        ("crates/foo/tests/common/mod.rs", "pub fn h(){}"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-wide",
            &["crates/foo/src/lib.rs"],
            FeatureCheck::Test {
                command: "cargo test -p foo".into(),
            },
        ),
        mk_node(
            "cap-narrow",
            &["crates/foo/src/lib.rs"],
            FeatureCheck::Test {
                command: "cargo test -p foo --test bar".into(),
            },
        ),
    ]);
    let graph = CodeGraph::default();
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    wf(
        root,
        "crates/foo/tests/other.rs",
        "fn other(){ assert!(true); }",
    );
    let d1 = compute_feature_input_digests(root, &reg, &graph).expect("d1");
    assert_ne!(d1["cap-wide"], d0["cap-wide"]);
    assert_eq!(d1["cap-narrow"], d0["cap-narrow"]);
    wf(
        root,
        "crates/foo/tests/common/mod.rs",
        "pub fn h(){ let _=1; }",
    );
    let d2 = compute_feature_input_digests(root, &reg, &graph).expect("d2");
    assert_ne!(d2["cap-narrow"], d1["cap-narrow"]);
}

#[test]
fn b2_multihop_test_mod_edges_followed_without_prod_mod_fanout() {
    let tmp = TestScratch::new("feature-closure", "b2");
    let root = &tmp.0;
    for (p, b) in [
        ("crates/p/tests/a.rs", "mod common;"),
        ("crates/p/tests/common/mod.rs", "mod sub;"),
        ("crates/p/tests/common/sub.rs", "pub fn s(){}"),
        ("crates/p/src/lib.rs", "mod u;"),
        ("crates/p/src/u.rs", "pub fn u(){}"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-test",
            &["crates/p/tests/a.rs"],
            FeatureCheck::Test {
                command: "cargo test -p p --test a".into(),
            },
        ),
        mk_node(
            "cap-prod",
            &["crates/p/src/lib.rs"],
            FeatureCheck::Test {
                command: "cargo test -p p --lib".into(),
            },
        ),
    ]);
    let graph = CodeGraph {
        units: Vec::new(),
        edges: vec![
            edge(
                "crates/p/tests/a.rs",
                "crates/p/tests/common/mod.rs",
                EdgeKind::Mod,
                Scope::Test,
            ),
            edge(
                "crates/p/tests/common/mod.rs",
                "crates/p/tests/common/sub.rs",
                EdgeKind::Mod,
                Scope::Test,
            ),
            edge(
                "crates/p/src/lib.rs",
                "crates/p/src/u.rs",
                EdgeKind::Mod,
                Scope::Prod,
            ),
        ],
        files: BTreeMap::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    wf(
        root,
        "crates/p/tests/common/sub.rs",
        "pub fn s(){ let _=1; }",
    );
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("d1")["cap-test"],
        d0["cap-test"]
    );
    // prod `mod` edge without `use` is not expanded by `cap-prod` (only seed is lib.rs? Wait: `--lib` seeds src; verify direct non-seed isolation)
    let reg_iso = mk_reg(vec![mk_node(
        "cap-prod",
        &["crates/p/src/lib.rs"],
        FeatureCheck::Test {
            command: "echo ok".into(),
        },
    )]);
    let p0 = compute_feature_input_digests(root, &reg_iso, &graph).expect("p0");
    wf(root, "crates/p/src/u.rs", "pub fn u(){ let _=2; }");
    assert_eq!(
        compute_feature_input_digests(root, &reg_iso, &graph).expect("p1")["cap-prod"],
        p0["cap-prod"]
    );
}

#[test]
fn b3_and_b4_docs_shell_refs_and_web_root_inputs_are_tracked() {
    let tmp = TestScratch::new("feature-closure", "b3b4");
    let root = &tmp.0;
    for (p, b) in [
        ("scripts/check-docs.py", "# docs"),
        ("README.md", "# r"),
        ("AGENTS.md", "# a"),
        ("deploy/backup/README.md", "# b"),
        (
            "scripts/blackbox/test-e2e-stub.sh",
            "# shellcheck source=deploy/test-common.sh\n. \"$1/assertions.sh\"\n",
        ),
        ("scripts/blackbox/assertions.sh", "ok(){ :; }"),
        ("deploy/test-common.sh", "tc(){ :; }"),
        ("scripts/web-e2e.sh", "#!/bin/sh"),
        ("web/index.html", "<html>1</html>"),
        ("web/pnpm-workspace.yaml", "packages: []"),
        ("rsi/scenarios/web-dependencies-reviewed", "abc"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-docs",
            &[],
            FeatureCheck::Test {
                command: "python3 scripts/check-docs.py".into(),
            },
        ),
        mk_node(
            "cap-sh",
            &[],
            FeatureCheck::Test {
                command: "bash scripts/blackbox/test-e2e-stub.sh".into(),
            },
        ),
        mk_node(
            "cap-web",
            &[],
            FeatureCheck::Test {
                command: "bash scripts/web-e2e.sh".into(),
            },
        ),
    ]);
    let g = CodeGraph::default();
    let d0 = compute_feature_input_digests(root, &reg, &g).expect("d0");
    wf(root, "README.md", "# r2");
    let d1 = compute_feature_input_digests(root, &reg, &g).expect("d1");
    assert_ne!(d1["cap-docs"], d0["cap-docs"]);
    wf(root, "deploy/backup/README.md", "# b2");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &g).expect("d2")["cap-docs"],
        d1["cap-docs"]
    );
    wf(root, "deploy/test-common.sh", "tc(){ echo 1; }");
    let d3 = compute_feature_input_digests(root, &reg, &g).expect("d3");
    assert_ne!(d3["cap-sh"], d0["cap-sh"]);
    wf(root, "scripts/blackbox/assertions.sh", "ok(){ echo 1; }");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &g).expect("d4")["cap-sh"],
        d3["cap-sh"]
    );
    wf(root, "web/index.html", "<html>2</html>");
    let d5 = compute_feature_input_digests(root, &reg, &g).expect("d5");
    assert_ne!(d5["cap-web"], d0["cap-web"]);
    wf(root, "rsi/scenarios/web-dependencies-reviewed", "def");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &g).expect("d6")["cap-web"],
        d5["cap-web"]
    );
}

#[test]
fn v3_b1_b2_code_health_docs_reconcile_manifest_and_exclusions() {
    let tmp = TestScratch::new("feature-closure", "b1b2");
    let root = &tmp.0;
    let h = "a".repeat(64);
    for (p, b) in [
        ("scripts/check-docs.py", "# docs"),
        ("docs/feature-map/registry.json", "{}"),
        ("crates/spawn-cli/src/serve.rs", "const ROUTES = [];"),
        (
            "crates/spawn-node-proto/src/terminal_bridge.rs",
            "enum X {}",
        ),
        ("web/src/navigation.ts", "export type NavView = \"home\";"),
        ("web/src/App.tsx", "export const App = 1;"),
        (
            "deploy/systemd/README.md",
            &format!("{h}  deploy/session-backup.sh\n"),
        ),
        ("deploy/session-backup.sh", "#!/bin/sh\n"),
        (
            "web/src/components/ui/affectui.sha256",
            &format!("{h}  button.tsx\n"),
        ),
        ("web/src/components/ui/button.tsx", "export const B = 1;"),
        (
            "crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256",
            &format!("{h}  hello.json\n"),
        ),
        ("crates/spawn-core/testdata/spawn-ipc-v1/hello.json", "{}"),
        ("crates/other/src/lib.rs", "pub fn x() -> u32 { 1 }"),
        ("crates/other/src/note.md", "# doc"),
        ("rsi/scenarios/check-code-health.sh", "#!/bin/sh\n"),
        (".claude/local.md", "ignored"),
    ] {
        wf(root, p, b);
    }
    let mut reg = mk_reg(vec![
        mk_node(
            "cap-docs",
            &[],
            FeatureCheck::Test {
                command: "python3 scripts/check-docs.py".into(),
            },
        ),
        mk_node(
            "cap-health",
            &[],
            FeatureCheck::Scenario {
                name: "check-code-health".into(),
            },
        ),
    ]);
    reg.boundary = BoundaryPolicy::default_spawn_boundary();
    let g = CodeGraph::default();
    let d0 = compute_feature_input_digests(root, &reg, &g).expect("d0");

    // B1: code-health tracks crates/, ignores .md
    wf(root, "crates/other/src/note.md", "# doc2");
    let after_md = compute_feature_input_digests(root, &reg, &g).expect("md");
    assert_eq!(after_md["cap-health"], d0["cap-health"]);
    wf(root, "crates/other/src/lib.rs", "pub fn x() -> u32 { 2 }");
    let d1 = compute_feature_input_digests(root, &reg, &g).expect("code");
    assert_ne!(d1["cap-health"], after_md["cap-health"]);
    // B2: unrelated crate content edit does NOT move docs; excluded .claude/*.md does NOT move docs
    assert_eq!(d1["cap-docs"], after_md["cap-docs"]);
    wf(root, ".claude/local.md", "ignored2");
    assert_eq!(
        compute_feature_input_digests(root, &reg, &g).expect("ex")["cap-docs"],
        after_md["cap-docs"]
    );

    // B2: reconcile files & checksum targets DO move docs
    for (p, b) in [
        ("crates/spawn-cli/src/serve.rs", "const ROUTES = [1];"),
        (
            "crates/spawn-node-proto/src/terminal_bridge.rs",
            "enum X { A }",
        ),
        ("web/src/navigation.ts", "export type NavView = \"ops\";"),
        ("web/src/App.tsx", "export const App = 2;"),
        ("deploy/session-backup.sh", "#!/bin/sh\necho 1\n"),
        ("web/src/components/ui/button.tsx", "export const B = 2;"),
        (
            "crates/spawn-core/testdata/spawn-ipc-v1/hello.json",
            "{\"a\":1}",
        ),
        ("crates/other/src/wild.rs", "pub fn w() {}"),
    ] {
        let prev = compute_feature_input_digests(root, &reg, &g).expect("prev")["cap-docs"];
        wf(root, p, b);
        assert_ne!(
            compute_feature_input_digests(root, &reg, &g).expect("next")["cap-docs"],
            prev,
            "docs digest failed to move for {p}"
        );
    }
}

#[test]
fn v3_b3_b4_spawn_bin_and_pure_bin_rs_refs() {
    let tmp = TestScratch::new("feature-closure", "b3b4");
    let root = &tmp.0;
    for (p, b) in [
        ("rsi/scenarios/uses-bin.sh", "#!/bin/sh\n$SPAWN_BIN serve\n"),
        ("rsi/scenarios/script-only.sh", "#!/bin/sh\necho ok\n"),
        (
            "rsi/scenarios/other-matrix.sh",
            "#!/bin/sh\n$SPAWN_BIN run\n",
        ),
        ("crates/spawn-cli/src/main.rs", "fn main(){}"),
        ("crates/spawn-cli/src/home.rs", "pub fn h(){}"),
        ("crates/spawn-cli/src/tests.rs", "fn t(){}"),
        ("crates/binpkg/src/main.rs", "fn main(){}"),
        ("crates/binpkg/src/mod_a.rs", "pub fn a(){}"),
        ("crates/binpkg/src/unit_tests.rs", "fn u(){}"),
        (
            "crates/binpkg/tests/it.rs",
            "let p = \"../../web/src/cost.ts\";",
        ),
        ("web/src/cost.ts", "export const c = 1;"),
        ("scripts/e2e.sh", "echo e2e"),
        ("scripts/blackbox/run.sh", "e2e=${1:-$here/../e2e.sh}\n"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-bb",
            &[],
            FeatureCheck::Scenario {
                name: "uses-bin".into(),
            },
        ),
        mk_node(
            "cap-so",
            &["rsi/scenarios/other-matrix.sh"],
            FeatureCheck::Scenario {
                name: "script-only".into(),
            },
        ),
        mk_node(
            "cap-bin",
            &[],
            FeatureCheck::Test {
                command: "cargo test -p binpkg --test it".into(),
            },
        ),
        mk_node(
            "cap-eq",
            &[],
            FeatureCheck::Test {
                command: "bash scripts/blackbox/run.sh".into(),
            },
        ),
    ]);
    let graph = CodeGraph::default();
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");

    wf(root, "crates/spawn-cli/src/home.rs", "pub fn h(){let _=1;}");
    let d1 = compute_feature_input_digests(root, &reg, &graph).expect("d1");
    assert_ne!(d1["cap-bb"], d0["cap-bb"]);
    assert_eq!(d1["cap-so"], d0["cap-so"]);
    wf(root, "crates/spawn-cli/src/tests.rs", "fn t(){let _=1;}");
    assert_eq!(
        compute_feature_input_digests(root, &reg, &graph).expect("t")["cap-bb"],
        d1["cap-bb"]
    );

    wf(root, "crates/binpkg/src/mod_a.rs", "pub fn a(){let _=1;}");
    let b1 = compute_feature_input_digests(root, &reg, &graph).expect("b1");
    assert_ne!(b1["cap-bin"], d0["cap-bin"]);
    wf(root, "web/src/cost.ts", "export const c = 2;");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("b2")["cap-bin"],
        b1["cap-bin"]
    );
    wf(root, "scripts/e2e.sh", "echo e2e-2");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("eq")["cap-eq"],
        d0["cap-eq"]
    );
}

#[test]
fn v3_b5_inline_test_and_via() {
    let tmp = TestScratch::new("feature-closure", "b5");
    let root = &tmp.0;
    for (p, b) in [
        ("crates/b5/src/owned.rs", "fn o(){}"),
        ("crates/dep/src/dep.rs", "fn d(){}"),
        ("crates/dep/src/barrel.rs", "pub use crate::dep;"),
        ("crates/dep/src/owned_test_dep.rs", "fn td(){}"),
        ("crates/dep/src/dep_test_dep.rs", "fn dtd(){}"),
        ("crates/other/src/extra_owned.rs", "fn eo(){}"),
        ("crates/other/src/unrelated_dep.rs", "fn ud(){}"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![mk_node(
        "cap-b5",
        &["crates/b5/src/owned.rs", "crates/other/src/extra_owned.rs"],
        FeatureCheck::Test {
            command: "cargo test -p b5 --lib".into(),
        },
    )]);
    let mut e_via = edge(
        "crates/b5/src/owned.rs",
        "crates/dep/src/dep.rs",
        EdgeKind::Use,
        Scope::Prod,
    );
    e_via.via = Some("crates/dep/src/barrel.rs".into());
    let graph = CodeGraph {
        units: Vec::new(),
        edges: vec![
            e_via,
            edge(
                "crates/b5/src/owned.rs",
                "crates/dep/src/owned_test_dep.rs",
                EdgeKind::Use,
                Scope::Test,
            ),
            edge(
                "crates/dep/src/dep.rs",
                "crates/dep/src/dep_test_dep.rs",
                EdgeKind::Use,
                Scope::Test,
            ),
            edge(
                "crates/other/src/extra_owned.rs",
                "crates/other/src/unrelated_dep.rs",
                EdgeKind::Use,
                Scope::Prod,
            ),
        ],
        files: BTreeMap::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    wf(
        root,
        "crates/dep/src/barrel.rs",
        "pub use crate::dep; // changed",
    );
    let v1 = compute_feature_input_digests(root, &reg, &graph).expect("v1");
    assert_ne!(v1["cap-b5"], d0["cap-b5"]);
    wf(
        root,
        "crates/dep/src/owned_test_dep.rs",
        "fn td(){let _=1;}",
    );
    let v2 = compute_feature_input_digests(root, &reg, &graph).expect("v2");
    assert_ne!(v2["cap-b5"], v1["cap-b5"]);
    wf(root, "crates/dep/src/dep_test_dep.rs", "fn dtd(){let _=1;}");
    assert_eq!(
        compute_feature_input_digests(root, &reg, &graph).expect("v3")["cap-b5"],
        v2["cap-b5"]
    );
    wf(
        root,
        "crates/other/src/unrelated_dep.rs",
        "fn ud(){let _=1;}",
    );
    assert_eq!(
        compute_feature_input_digests(root, &reg, &graph).expect("no-bfs")["cap-b5"],
        v2["cap-b5"]
    );
    wf(root, "crates/other/src/extra_owned.rs", "fn eo(){let _=1;}");
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("owned")["cap-b5"],
        v2["cap-b5"]
    );
}

#[test]
fn v3_pg_sql_manifest_and_symlink_exclusion() {
    let tmp = TestScratch::new("feature-closure", "pgsym");
    let root = &tmp.0;
    for (p, b) in [
        ("crates/app/src/lib.rs", "pub fn a(){}"),
        ("crates/spawn-postgres/src/lib.rs", "pub fn pg(){}"),
        ("crates/spawn-postgres/sql/schema.sql", "CREATE TABLE t();"),
        ("scripts/e2e.sh", "echo e2e"),
    ] {
        wf(root, p, b);
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("scripts/e2e.sh"), root.join("scripts/link.sh"))
        .expect("symlink");
    let reg = mk_reg(vec![mk_node(
        "cap-pg",
        &[],
        FeatureCheck::Test {
            command: "cargo test -p app --lib".into(),
        },
    )]);
    let graph = CodeGraph {
        units: vec![Unit {
            id: "cargo:spawn-postgres".into(),
            kind: UnitKind::CargoPackage,
            root: "crates/spawn-postgres".into(),
            entry_files: Vec::new(),
            declared_units: Vec::new(),
        }],
        edges: vec![edge(
            "crates/app/src/lib.rs",
            "crates/spawn-postgres/src/lib.rs",
            EdgeKind::Use,
            Scope::Prod,
        )],
        files: [(
            "crates/spawn-postgres/src/lib.rs".into(),
            FileInfo {
                language: Language::Rust,
                unit: Some("cargo:spawn-postgres".into()),
                class: FileClass::Source,
                parsed: true,
            },
        )]
        .into_iter()
        .collect(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    wf(
        root,
        "crates/spawn-postgres/sql/schema.sql",
        "CREATE TABLE t2();",
    );
    assert_ne!(
        compute_feature_input_digests(root, &reg, &graph).expect("pg")["cap-pg"],
        d0["cap-pg"]
    );
    #[cfg(unix)]
    {
        let mut walked = FileSet::new();
        walk(root, "", &CompiledBoundary::new(&reg.boundary), &mut walked);
        assert!(!walked.contains("scripts/link.sh"));
    }
}

#[test]
fn v3_r3_b1_b2_truth_help_and_spawn_core() {
    let tmp = TestScratch::new("feature-closure", "r3a");
    let root = &tmp.0;
    for (p, b) in [
        ("docs/feature-map/registry.json", "{}"),
        ("docs/api.md", "# api"),
        ("crates/spawn-core/src/lib.rs", "pub fn c(){}"),
        ("crates/spawn-cli/src/integrate.rs", "pub fn i(){}"),
        ("crates/spawn-host/Cargo.toml", "[package]\nname=\"h\""),
        ("web/src/button.tsx", "export const B = 1;"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-sync",
            &[],
            FeatureCheck::Test {
                command: "cargo test -p spawn-cli --test features_sync".into(),
            },
        ),
        mk_node(
            "cap-help",
            &[],
            FeatureCheck::Test {
                command: "cargo test -p spawn-cli --test help".into(),
            },
        ),
        mk_node(
            "cap-core",
            &[],
            FeatureCheck::Test {
                command: "cargo test -p spawn-core".into(),
            },
        ),
    ]);
    let graph = CodeGraph::default();
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    let chg = |p: &str, b: &str| {
        wf(root, p, b);
        compute_feature_input_digests(root, &reg, &graph).expect(p)
    };
    let reg_d = chg("docs/feature-map/registry.json", "{\"v\":1}");
    assert!(reg_d["cap-sync"] != d0["cap-sync"] && reg_d["cap-help"] != d0["cap-help"]);
    let wild_d = chg("wild.txt", "x");
    assert!(wild_d["cap-sync"] != reg_d["cap-sync"] && wild_d["cap-help"] != reg_d["cap-help"]);
    let btn_d = chg("web/src/button.tsx", "export const B = 2;");
    assert!(btn_d["cap-sync"] != wild_d["cap-sync"] && btn_d["cap-help"] != wild_d["cap-help"]);
    assert_ne!(
        chg("crates/spawn-cli/src/integrate.rs", "pub fn i(){1;}")["cap-core"],
        d0["cap-core"]
    );
    let host_d = chg("crates/spawn-host/Cargo.toml", "[package]\nname=\"h2\"");
    assert_ne!(host_d["cap-core"], d0["cap-core"]);
    assert_ne!(chg("docs/api.md", "# api2")["cap-core"], host_d["cap-core"]);
}

#[test]
fn v3_r3_b3_b5_hc_and_backticks() {
    let tmp = TestScratch::new("feature-closure", "r3b");
    let root = &tmp.0;
    for (p, b) in [
        ("crates/spawn-host/tests/hc.rs", "let _ = \"spawn-hc\";"),
        ("crates/spawn-hc/src/main.rs", "fn main(){}"),
        ("crates/ghostty-vt/src/lib.rs", "pub fn g(){}"),
        ("web/src/missionTimeline.ts", "export const T = 1;"),
        (
            "rsi/scenarios/tpl.sh",
            "x=`${env.BB_TREE}/web/src/missionTimeline.ts`\n",
        ),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-hc",
            &[],
            FeatureCheck::Test {
                command: "cargo test -p spawn-host --test hc".into(),
            },
        ),
        mk_node(
            "cap-tpl",
            &[],
            FeatureCheck::Scenario { name: "tpl".into() },
        ),
    ]);
    let graph = CodeGraph::default();
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    for (p, b, id) in [
        ("crates/spawn-hc/src/main.rs", "fn main(){1;}", "cap-hc"),
        ("crates/ghostty-vt/src/lib.rs", "pub fn g(){1;}", "cap-hc"),
        (
            "web/src/missionTimeline.ts",
            "export const T = 2;",
            "cap-tpl",
        ),
    ] {
        wf(root, p, b);
        assert_ne!(
            compute_feature_input_digests(root, &reg, &graph).expect(p)[id],
            d0[id]
        );
    }
}

fn r3_b4_graph() -> CodeGraph {
    let pkgs = [
        (
            "cargo:spawn-postgres",
            "crates/spawn-postgres",
            "crates/spawn-postgres/src/lib.rs",
        ),
        (
            "cargo:spawn-cli",
            "crates/spawn-cli",
            "crates/spawn-cli/src/main.rs",
        ),
    ];
    CodeGraph {
        units: pkgs
            .iter()
            .map(|(id, r, _)| Unit {
                id: (*id).into(),
                kind: UnitKind::CargoPackage,
                root: (*r).into(),
                entry_files: Vec::new(),
                declared_units: Vec::new(),
            })
            .collect(),
        edges: vec![edge(
            "crates/spawn-cli/src/main.rs",
            "docs/feature-map/registry.json",
            EdgeKind::Include,
            Scope::Test,
        )],
        files: pkgs
            .iter()
            .map(|(id, _, f)| {
                (
                    (*f).into(),
                    FileInfo {
                        language: Language::Rust,
                        unit: Some((*id).into()),
                        class: FileClass::Source,
                        parsed: true,
                    },
                )
            })
            .collect(),
        diagnostics: Vec::new(),
        external_imports: 0,
    }
}

#[test]
fn v3_r3_b4_includes_and_pg_sql() {
    let tmp = TestScratch::new("feature-closure", "r3c");
    let root = &tmp.0;
    for (p, b) in [
        ("docs/feature-map/registry.json", "{}"),
        ("docs/api.md", "# api"),
        ("crates/spawn-core/testdata/spawn-ipc-v1/routes.json", "{}"),
        ("crates/spawn-cli/src/main.rs", "fn main(){}"),
        ("crates/spawn-cli/tests/verify_chain.rs", "fn vc(){}"),
        ("crates/spawn-postgres/src/lib.rs", "pub fn pg(){}"),
        ("crates/spawn-postgres/tests/first-shapes.sql", "-- sql"),
    ] {
        wf(root, p, b);
    }
    let reg = mk_reg(
        [
            (
                "cap-clippy",
                FeatureCheck::Check {
                    name: "clippy".into(),
                },
            ),
            (
                "cap-pg",
                FeatureCheck::Test {
                    command: "cargo test -p spawn-postgres".into(),
                },
            ),
            (
                "cap-cli-u",
                FeatureCheck::Test {
                    command: "cargo test -p spawn-cli serve::tests".into(),
                },
            ),
            (
                "cap-vc",
                FeatureCheck::Test {
                    command: "cargo test -p spawn-cli --test verify_chain".into(),
                },
            ),
        ]
        .into_iter()
        .map(|(id, chk)| mk_node(id, &[], chk))
        .collect(),
    );
    let graph = r3_b4_graph();
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    let chg = |p: &str, b: &str| {
        wf(root, p, b);
        compute_feature_input_digests(root, &reg, &graph).expect(p)
    };
    assert_ne!(
        chg("docs/feature-map/registry.json", "{\"v\":1}")["cap-clippy"],
        d0["cap-clippy"]
    );
    let api_d = chg("docs/api.md", "# api2");
    assert!(
        api_d["cap-clippy"] != d0["cap-clippy"]
            && api_d["cap-cli-u"] != d0["cap-cli-u"]
            && api_d["cap-vc"] == d0["cap-vc"]
    );
    assert_ne!(
        chg(
            "crates/spawn-core/testdata/spawn-ipc-v1/routes.json",
            "{\"r\":1}"
        )["cap-cli-u"],
        api_d["cap-cli-u"]
    );
    assert_ne!(
        chg("crates/spawn-postgres/tests/first-shapes.sql", "-- s2")["cap-pg"],
        d0["cap-pg"]
    );
}

fn r4_fixture_setup(root: &Path) -> (FeatureRegistry, CodeGraph) {
    for (rel, body) in [
        ("crates/spawn-cas/src/lib.rs", "pub fn c(){}"),
        (
            "crates/spawn-node-proto/testdata/node-protocol-v1/tree/sub/001.sh",
            "echo 1",
        ),
        (
            "crates/spawn-node-proto/testdata/node-protocol-v1/result.log",
            "line1\n",
        ),
        ("crates/spawn-node-proto/testdata/secret.key", "k1"),
        ("crates/spawn-node-proto/src/lib.rs", "pub fn p(){}"),
        ("transient.log", "t1\n"),
        ("crates/spawn-postgres/src/lib.rs", "pub fn pg(){}"),
        ("crates/spawn-postgres/tests/grading.rs", "fn g(){}"),
        (
            "crates/spawn-core/testdata/context-v1/task-contract.ctx",
            "tc1",
        ),
        (
            "crates/spawn-core/testdata/context-v1/handoff-packet.ctx",
            "hp1",
        ),
        ("docs/feature-map/registry.json", "{}"),
        ("rsi/scenarios/052.sh", "echo 52"),
        ("web/src/index.css", "body{}"),
    ] {
        wf(root, rel, body);
    }
    let mut reg = mk_reg(
        [
            ("cap-cas", "cargo test -p spawn-cas"),
            ("cap-pg", "cargo test -p spawn-postgres --test grading"),
            ("cap-proto", "cargo test -p spawn-node-proto"),
            (
                "cap-reg",
                "cargo test -p spawn-cli feature_map::tests::registry",
            ),
        ]
        .into_iter()
        .map(|(id, cmd)| {
            mk_node(
                id,
                &[],
                FeatureCheck::Test {
                    command: cmd.into(),
                },
            )
        })
        .collect(),
    );
    reg.boundary = BoundaryPolicy::default_spawn_boundary();
    let pkgs = [
        ("cargo:spawn-cas", "crates/spawn-cas"),
        ("cargo:spawn-postgres", "crates/spawn-postgres"),
    ];
    let graph = CodeGraph {
        units: pkgs
            .iter()
            .map(|(uid, dir)| Unit {
                id: (*uid).into(),
                kind: UnitKind::CargoPackage,
                root: (*dir).into(),
                entry_files: Vec::new(),
                declared_units: Vec::new(),
            })
            .collect(),
        edges: Vec::new(),
        files: pkgs
            .iter()
            .map(|(uid, dir)| {
                (
                    format!("{dir}/src/lib.rs"),
                    FileInfo {
                        language: Language::Rust,
                        unit: Some((*uid).into()),
                        class: FileClass::Source,
                        parsed: true,
                    },
                )
            })
            .collect(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    (reg, graph)
}

#[test]
fn v3_r4_b1_b2_b3_s1_fixtures_pg_ctx_registry_and_log() {
    let tmp = TestScratch::new("feature-closure", "r4a");
    let root = &tmp.0;
    let (reg, graph) = r4_fixture_setup(root);
    let d0 = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    let chg = |rel: &str, body: &str| {
        wf(root, rel, body);
        compute_feature_input_digests(root, &reg, &graph).expect(rel)
    };
    assert_ne!(
        chg(
            "crates/spawn-node-proto/testdata/node-protocol-v1/tree/sub/001.sh",
            "echo 2"
        )["cap-cas"],
        d0["cap-cas"]
    );
    let pg_tc = chg(
        "crates/spawn-core/testdata/context-v1/task-contract.ctx",
        "tc2",
    );
    assert_ne!(pg_tc["cap-pg"], d0["cap-pg"]);
    assert_ne!(
        chg(
            "crates/spawn-core/testdata/context-v1/handoff-packet.ctx",
            "hp2"
        )["cap-pg"],
        pg_tc["cap-pg"]
    );
    let log_d = chg(
        "crates/spawn-node-proto/testdata/node-protocol-v1/result.log",
        "line2\n",
    );
    assert_ne!(log_d["cap-proto"], d0["cap-proto"]);
    assert_eq!(
        chg("crates/spawn-node-proto/testdata/secret.key", "k2")["cap-proto"],
        log_d["cap-proto"]
    );
    assert_eq!(
        chg("transient.log", "t2\n")["cap-proto"],
        log_d["cap-proto"]
    );
    assert_eq!(
        chg("web/src/index.css", "body{color:red}")["cap-reg"],
        d0["cap-reg"]
    );
    fs::remove_file(root.join("rsi/scenarios/052.sh")).expect("rm 052");
    let rm_d = compute_feature_input_digests(root, &reg, &graph).expect("rm");
    assert_ne!(rm_d["cap-reg"], d0["cap-reg"]);
    assert_ne!(
        chg("rsi/backlog/999.json", "{}")["cap-reg"],
        rm_d["cap-reg"]
    );
}

fn r4_b4_graph() -> CodeGraph {
    let defs = [
        (
            "cargo:spawn-host",
            "crates/spawn-host",
            vec!["cargo:spawn-core"],
        ),
        ("cargo:spawn-core", "crates/spawn-core", vec![]),
        (
            "cargo:spawn-postgres",
            "crates/spawn-postgres",
            vec!["cargo:spawn-kdf"],
        ),
        ("cargo:spawn-kdf", "crates/spawn-kdf", vec![]),
    ];
    CodeGraph {
        units: defs
            .iter()
            .map(|(uid, root_dir, deps)| Unit {
                id: (*uid).into(),
                kind: UnitKind::CargoPackage,
                root: (*root_dir).into(),
                entry_files: Vec::new(),
                declared_units: deps.iter().map(|dep| (*dep).into()).collect(),
            })
            .collect(),
        edges: vec![edge(
            "crates/spawn-core/src/grant.rs",
            "crates/spawn-core/src/node_proto/node_owned_env.json",
            EdgeKind::Include,
            Scope::Prod,
        )],
        files: [
            ("crates/spawn-host/src/lib.rs", "cargo:spawn-host"),
            ("crates/spawn-core/src/lib.rs", "cargo:spawn-core"),
            ("crates/spawn-postgres/src/lib.rs", "cargo:spawn-postgres"),
            ("crates/spawn-kdf/src/lib.rs", "cargo:spawn-kdf"),
        ]
        .into_iter()
        .map(|(rel, uid)| {
            (
                rel.into(),
                FileInfo {
                    language: Language::Rust,
                    unit: Some(uid.into()),
                    class: FileClass::Source,
                    parsed: true,
                },
            )
        })
        .collect(),
        diagnostics: Vec::new(),
        external_imports: 0,
    }
}

#[test]
fn v3_r4_b4_cargo_crate_src_declared_units_and_dev_deps() {
    let tmp = TestScratch::new("feature-closure", "r4b");
    let root = &tmp.0;
    for (rel, body) in [
        (
            "crates/spawn-host/Cargo.toml",
            "[dev-dependencies]\nspawn-postgres = { path = \"../spawn-postgres\" }\n",
        ),
        ("crates/spawn-host/tests/herdr_core.rs", "fn hc(){}"),
        ("crates/spawn-host/tests/other.rs", "fn o(){}"),
        ("crates/spawn-host/src/lib.rs", "pub fn h(){}"),
        ("crates/spawn-host/src/merkle_merge.rs", "pub fn mm(){}"),
        ("crates/spawn-core/src/lib.rs", "pub fn c(){}"),
        ("crates/spawn-core/src/l0_budget.rs", "pub fn l0(){}"),
        ("crates/spawn-core/src/grant.rs", "pub fn g(){}"),
        ("crates/spawn-core/src/node_proto/node_owned_env.json", "[]"),
        ("crates/spawn-core/src/tests.rs", "fn ut(){}"),
        ("crates/spawn-postgres/src/lib.rs", "pub fn pg(){}"),
        ("crates/spawn-postgres/src/swe_redact.rs", "pub fn sr(){}"),
        ("crates/spawn-postgres/src/testing.rs", "pub fn tst(){}"),
        ("crates/spawn-kdf/src/lib.rs", "pub fn kdf(){}"),
    ] {
        wf(root, rel, body);
    }
    let reg = mk_reg(vec![mk_node(
        "cap-herdr",
        &[],
        FeatureCheck::Test {
            command: "cargo test -p spawn-host --test herdr_core".into(),
        },
    )]);
    let graph = r4_b4_graph();
    let mut prev = compute_feature_input_digests(root, &reg, &graph).expect("d0")["cap-herdr"];
    for rel in [
        "crates/spawn-core/src/l0_budget.rs",
        "crates/spawn-host/src/merkle_merge.rs",
        "crates/spawn-postgres/src/swe_redact.rs",
        "crates/spawn-postgres/src/testing.rs",
        "crates/spawn-kdf/src/lib.rs",
        "crates/spawn-core/src/node_proto/node_owned_env.json",
    ] {
        wf(root, rel, "changed");
        let next = compute_feature_input_digests(root, &reg, &graph).expect(rel)["cap-herdr"];
        assert_ne!(next, prev, "expected digest move for {rel}");
        prev = next;
    }
    for unchanged in [
        "crates/spawn-core/src/tests.rs",
        "crates/spawn-host/tests/other.rs",
    ] {
        wf(root, unchanged, "changed");
        let next = compute_feature_input_digests(root, &reg, &graph).expect(unchanged)["cap-herdr"];
        assert_eq!(next, prev, "expected unchanged digest for {unchanged}");
    }
}

#[test]
fn v3_r5_b1_check_web_cross_dir_inputs() {
    let tmp = TestScratch::new("feature-closure", "r5b1");
    let root = &tmp.0;
    for (rel, body) in [
        ("rsi/scenarios/check-web.sh", "#!/bin/sh\n"),
        ("scripts/web-e2e.sh", "#!/bin/sh\n"),
        (
            "crates/spawn-node-proto/testdata/spawn-e2e-v2/vectors.json",
            "[]",
        ),
        (
            "crates/spawn-node-proto/testdata/pkcs8-ed25519-v2/vectors.json",
            "[]",
        ),
        ("crates/spawn-node-proto/src/lib.rs", "pub fn p(){}"),
        ("docs/feature-map/registry.json", "{}"),
        ("docs/ops.md", "ok"),
        ("web/src/note.md", "ok"),
    ] {
        wf(root, rel, body);
    }
    let reg = mk_reg(vec![
        mk_node(
            "cap-web",
            &[],
            FeatureCheck::Scenario {
                name: "check-web".into(),
            },
        ),
        mk_node(
            "cap-web-e2e",
            &[],
            FeatureCheck::Test {
                command: "bash scripts/web-e2e.sh".into(),
            },
        ),
    ]);
    let graph = CodeGraph::default();
    let mut prev = compute_feature_input_digests(root, &reg, &graph).expect("d0");
    for rel in [
        "crates/spawn-node-proto/testdata/spawn-e2e-v2/vectors.json",
        "crates/spawn-node-proto/testdata/pkcs8-ed25519-v2/vectors.json",
        "docs/feature-map/registry.json",
        "docs/ops.md",
        "web/src/note.md",
    ] {
        wf(root, rel, "changed");
        let next = compute_feature_input_digests(root, &reg, &graph).expect(rel);
        assert_ne!(next["cap-web"], prev["cap-web"], "expected move for {rel}");
        if rel == "docs/ops.md" {
            assert_eq!(next["cap-web-e2e"], prev["cap-web-e2e"]);
        }
        prev = next;
    }
    wf(root, "crates/spawn-node-proto/src/lib.rs", "pub fn p(){1;}");
    assert_eq!(
        compute_feature_input_digests(root, &reg, &graph).expect("proto")["cap-web"],
        prev["cap-web"]
    );
}
