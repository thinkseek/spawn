#![allow(missing_docs)]

use std::collections::BTreeMap;
use std::fmt::Write as _;

use spawn_check::{
    CheckKind, ExplicitPathRole, LintAuditMode, Severity, audit_cargo_manifest,
    audit_commit_map_usage, audit_core_purity, audit_crate_lint_attrs,
    audit_crate_lint_attrs_allowing, audit_rust_lints, audit_rust_tests,
    check_explicit_path_endpoint, file_inner_attr_signature, is_regular_diff_mode,
    module_directory, parse_ls_tree_modes, parse_ls_tree_name_only_z, parse_raw_diff_z,
    resolve_mod_candidates, tree_mode_map, verify_pure_move, verify_pure_move_with_head_tree,
};

#[test]
fn catches_empty_tautological_no_assert_and_swallowed_tests() {
    let src = r"
        #[test]
        fn empty_one() {}

        #[test]
        fn noop_unit() {
            ();
        }

        #[test]
        fn assert_true_only() {
            assert!(true);
        }

        #[test]
        fn assert_eq_same() {
            let value = 42;
            assert_eq!(value, value);
        }

        #[test]
        fn assert_inline_eq_same() {
            let x = 7;
            assert!(x == x);
        }

        #[test]
        fn no_assertion_body() {
            let x = 1 + 2;
            let _y = x * 3;
        }

        #[test]
        fn swallowed_check() {
            let _ = verify_something();
        }

        #[test]
        fn valid_test_with_cleanup() {
            let got = 2 + 2;
            assert_eq!(got, 4);
            let _ = std::option::Option::Some(got);
        }

        #[test]
        #[should_panic]
        fn panic_test_needs_no_assert() {
            let v: Vec<i32> = Vec::new();
            let _ = v[0];
        }
    ";

    let diags = audit_rust_tests("crates/demo/src/lib.rs", src);
    let kinds: Vec<CheckKind> = diags.iter().map(|d| d.kind).collect();
    assert!(kinds.contains(&CheckKind::EmptyTestBody), "{diags:?}");
    // Codex High R3 P2-8: only `assert!(true)` is a provably deterministic
    // tautology here. `assert_eq!(value, value)` compares a variable and
    // `assert!(x == x)` is a binary comparison with potentially overloaded
    // `PartialEq`; both are meaningful checks and no longer flagged.
    assert_eq!(
        kinds
            .iter()
            .filter(|&&k| k == CheckKind::TautologicalAssertion)
            .count(),
        1,
        "{diags:?}"
    );
    assert!(kinds.contains(&CheckKind::NoAssertions), "{diags:?}");
    assert!(kinds.contains(&CheckKind::SwallowedResult), "{diags:?}");
    // Valid tests must not produce any diagnostics.
    assert!(
        !diags
            .iter()
            .any(|d| d.message.contains("valid_test_with_cleanup")),
        "{diags:?}"
    );
    assert!(
        !diags
            .iter()
            .any(|d| d.message.contains("panic_test_needs_no_assert")),
        "{diags:?}"
    );
}

#[test]
fn cargo_manifest_and_crate_lint_guards() {
    let missing_lints = r#"
        [package]
        name = "rogue"
        version = "0.1.0"
    "#;
    let diags = audit_cargo_manifest("crates/rogue/Cargo.toml", missing_lints, true);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::MissingWorkspaceLints)
    );

    let override_lints = r#"
        [package]
        name = "rogue"
        build = "hack.rs"
        [lib]
        proc-macro = true
        [lints.clippy]
        all = "allow"
    "#;
    let diags = audit_cargo_manifest("crates/rogue/Cargo.toml", override_lints, true);
    assert!(diags.iter().any(|d| d.kind == CheckKind::BuildTimeConfig));
    assert!(diags.iter().any(|d| d.kind == CheckKind::LintOverride));

    let valid_toml = r#"
        [package]
        name = "good"
        version.workspace = true

        [lints]
        workspace = true
    "#;
    let clean = audit_cargo_manifest("crates/good/Cargo.toml", valid_toml, true);
    assert!(clean.is_empty(), "unexpected diagnostics: {clean:?}");

    let smuggled_rust = r"
        #![allow(clippy::all)]
        pub fn f() {}
    ";
    let rust_diags = audit_crate_lint_attrs("crates/good/src/lib.rs", smuggled_rust, true);
    assert!(
        rust_diags
            .iter()
            .any(|d| d.kind == CheckKind::DisallowedCrateAllow)
    );
    assert!(
        rust_diags
            .iter()
            .any(|d| d.kind == CheckKind::MissingForbidUnsafe)
    );

    let clean_rust = r"
        #![forbid(unsafe_code)]
        #![warn(missing_docs)]
        pub fn f() {}
    ";
    assert!(audit_crate_lint_attrs("crates/good/src/lib.rs", clean_rust, true).is_empty());
    assert!(
        audit_crate_lint_attrs_allowing(
            "crates/good/src/lib.rs",
            "#![forbid(unsafe_code)]\n#![allow(missing_docs)]\n",
            true,
            &["missing_docs"]
        )
        .is_empty()
    );
}

#[test]
fn pure_move_verifier_accepts_visibility_promotion_and_rejects_edits() {
    let base = r"
        use std::fmt::Write;

        fn helper(x: i32) -> i32 {
            let v = pair(x, x + 1,);
            v[0] + v[1]
        }

        pub fn top() -> i32 {
            helper(3)
        }
    ";
    let head = r"
        mod helper;
        use helper::helper;

        pub fn top() -> i32 {
            helper(3)
        }
    ";
    let added = r"
        pub(super) fn helper(x: i32) -> i32 {
            let v = pair(x, x + 1);
            v[0] + v[1]
        }
    ";
    let report = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head,
        &[("crates/demo/src/helper.rs", added)],
    );
    assert!(report.ok, "expected valid pure move, got: {report:?}");
    assert_eq!(report.moved_items, 1);

    // Mutating `+ 1` -> `+ 2` must fail pure move.
    let altered = added.replace("x + 1", "x + 2");
    let bad = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head,
        &[("crates/demo/src/helper.rs", &altered)],
    );
    assert!(!bad.ok);
    assert!(!bad.violations.is_empty());
}

#[test]
fn core_purity_and_commit_map_invariants() {
    let impure = r#"
        use std::fs::read_to_string;
        pub fn now() -> std::time::SystemTime {
            std::time::SystemTime::now()
        }
        #[cfg(test)]
        mod tests {
            #[test]
            fn ok_in_test() {
                let _ = std::fs::metadata(".");
            }
        }
    "#;
    let diags = audit_core_purity("crates/spawn-core/src/demo.rs", impure);
    assert_eq!(diags.len(), 2, "{diags:?}");
    assert!(diags.iter().all(|d| d.severity == Severity::Error));

    let raw_cmp = r"
        pub fn check_head(stored_commit: &str, live_sha: &str) -> bool {
            stored_commit == live_sha
        }
        pub fn check_mapped(map: &CommitMap, stored_commit: &str, live_sha: &str) -> bool {
            map.resolve_commit(stored_commit) == live_sha
        }
    ";
    let warnings = audit_commit_map_usage("crates/spawn-cli/src/verify.rs", raw_cmp);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].kind, CheckKind::UnmappedCommitCompare);
    assert!(warnings[0].message.contains("check_head"));
}

#[test]
fn bare_semicolon_after_comment_is_an_empty_test_body_at_attr_line() {
    // Mirrors scripts/rsi/test-gate.sh's `rust-emptied-comment` case: a body
    // containing only a comment and a bare `;` is an empty test body. syn 3
    // parses the bare `;` as `Stmt::Expr(Expr::Verbatim(empty), Some(_))`
    // (there is no `Stmt::Empty`), and the diagnostic anchors the
    // `#[test]` attribute at line 1.
    let src = r"#[test]
fn b() {
    // kept for later
    ;
}
";
    let diags = audit_rust_tests("crates/demo/src/lib.rs", src);
    let empty_bodies: Vec<_> = diags
        .iter()
        .filter(|d| d.kind == CheckKind::EmptyTestBody)
        .collect();
    assert_eq!(
        empty_bodies.len(),
        1,
        "expected one EmptyTestBody: {diags:?}"
    );
    assert_eq!(
        empty_bodies[0].line, 1,
        "attribute line must be reported: {diags:?}"
    );
    assert_eq!(empty_bodies[0].message, "test `b` has an empty body");
}

// ---------------------------------------------------------------------------
// Codex High R1 regression suite (P1-2 / P1-3 / P1-4 / P1-5 / P1-6 /
// P2-2 / P2-3 / P2-4 / P2-5).
// ---------------------------------------------------------------------------

#[test]
fn raw_diff_z_modes_and_symlink_rejection() {
    // Crafted `git diff --raw -z --no-renames` output: a regular added file
    // followed by an added symlink (mode 120000).
    let raw = b":100644 100644 abcdef0 1234567 A\0crates/demo/src/ok.rs\0\
                 :120000 120000 1111111 2222222 A\0crates/demo/src/link.rs\0";
    let records = parse_raw_diff_z(raw).expect("valid NUL records parse");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0].path, "crates/demo/src/ok.rs");
    assert_eq!(records[0].status, "A");
    assert!(is_regular_diff_mode(&records[0].src_mode));
    assert!(is_regular_diff_mode(&records[0].dst_mode));
    assert_eq!(records[1].src_mode, "120000");
    assert_eq!(records[1].dst_mode, "120000");
    assert!(!is_regular_diff_mode(&records[1].src_mode));
    assert!(!is_regular_diff_mode(&records[1].dst_mode));

    // Absent side (000000) and executable regular files are allowed.
    assert!(is_regular_diff_mode("000000"));
    assert!(is_regular_diff_mode("100644"));
    assert!(is_regular_diff_mode("100755"));
    // Gitlinks/submodules (160000) are never regular source.
    assert!(!is_regular_diff_mode("160000"));

    // A header with fewer than five whitespace fields is a parse error.
    let malformed = b":100644 100644 only-three\0x.rs\0";
    assert!(parse_raw_diff_z(malformed).is_err());
    // A header with no following NUL path is a parse error.
    let missing_path = b":100644 100644 a b M";
    assert!(parse_raw_diff_z(missing_path).is_err());
}

#[test]
fn manifest_structural_dotted_inline_and_malformed() {
    // P2-2: real TOML parsing must see through dotted keys.
    let dotted = r#"
        package.build = "hack.rs"
        lib.proc-macro = true
        lints.clippy.all = "allow"
    "#;
    let diags = audit_cargo_manifest("crates/rogue/Cargo.toml", dotted, true);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::BuildTimeConfig && d.message.contains("package.build")),
        "{diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::BuildTimeConfig && d.message.contains("proc-macro")),
        "{diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::LintOverride && d.message.contains("clippy")),
        "{diags:?}"
    );

    // Inline tables parse to the same structure as section headers.
    let inline = r#"
        package = { build = "inline-hack.rs" }
        lib = { proc-macro = true }
        lints = { clippy = { all = "allow" } }
    "#;
    let diags = audit_cargo_manifest("crates/rogue/Cargo.toml", inline, true);
    assert_eq!(
        diags
            .iter()
            .filter(|d| d.kind == CheckKind::BuildTimeConfig)
            .count(),
        2,
        "{diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.kind == CheckKind::LintOverride),
        "{diags:?}"
    );

    // Inline `lints = { workspace = true }` is the allowed inheritance form.
    let inherited = r#"
        package = { name = "good" }
        lints = { workspace = true }
    "#;
    assert!(audit_cargo_manifest("crates/good/Cargo.toml", inherited, true).is_empty());

    // `build = false` explicitly disables build-script discovery and is clean.
    let build_false = r#"
        [package]
        name = "good"
        build = false

        [lints]
        workspace = true
    "#;
    assert!(audit_cargo_manifest("crates/good/Cargo.toml", build_false, true).is_empty());

    // Malformed TOML yields a ParseError diagnostic rather than a panic.
    let bad_toml = "package = [\n";
    let diags = audit_cargo_manifest("crates/rogue/Cargo.toml", bad_toml, true);
    assert!(
        diags.iter().any(|d| d.kind == CheckKind::ParseError),
        "{diags:?}"
    );
}

#[test]
fn lint_attrs_cfg_attr_and_exact_unsafe_code() {
    // P2-3: a decoy `forbid(dead_code, reason = "unsafe_code")` must NOT
    // satisfy the exact `["unsafe_code"]` marker.
    let decoy = r#"
        #![forbid(dead_code, reason = "do not allow unsafe_code here")]
        pub fn f() {}
    "#;
    let diags = audit_crate_lint_attrs("crates/rogue/src/lib.rs", decoy, true);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::MissingForbidUnsafe),
        "decoy reason string must not count as the exact unsafe_code forbid: {diags:?}"
    );
    assert!(
        !diags
            .iter()
            .any(|d| d.kind == CheckKind::DisallowedCrateAllow),
        "forbid lists never emit allow diagnostics: {diags:?}"
    );

    // The exact marker is accepted and the crate is clean.
    let exact = "#![forbid(unsafe_code)]\npub fn f() {}\n";
    assert!(audit_crate_lint_attrs("crates/good/src/lib.rs", exact, true).is_empty());

    // A lint allow hidden behind `#[cfg_attr(not(test), ...)]` on a module is
    // recursed into and reported.
    let cfg_smuggle = r"
        #![forbid(unsafe_code)]
        #[cfg_attr(not(test), allow(clippy::all))]
        mod hidden {
            pub fn g() {}
        }
    ";
    let diags = audit_crate_lint_attrs("crates/rogue/src/lib.rs", cfg_smuggle, true);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::DisallowedCrateAllow
                && d.message.contains("allow(clippy::all)")),
        "cfg_attr payload must be audited: {diags:?}"
    );

    // An inner `#![allow(dead_code)]` inside an inline mod is found recursively.
    let inline_mod = r"
        #![forbid(unsafe_code)]
        mod hidden {
            #![allow(dead_code)]
            pub fn g() {}
        }
    ";
    let diags = audit_crate_lint_attrs("crates/rogue/src/lib.rs", inline_mod, true);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::DisallowedCrateAllow
                && d.message.contains("allow(dead_code)")),
        "nested inner allow must be reported: {diags:?}"
    );

    // The explicit exemption list still suppresses reviewed lint names.
    let exempt = r"
        #![forbid(unsafe_code)]
        mod hidden {
            #![allow(dead_code)]
        }
    ";
    assert!(
        audit_crate_lint_attrs_allowing("crates/good/src/lib.rs", exempt, true, &["dead_code"])
            .is_empty()
    );
}

#[test]
fn unchanged_existing_mod_decl_survives_split() {
    // P1-6: an unchanged `mod existing;` declaration in head must keep matching
    // the base declaration while another item is split into `mod moved;`.
    let base = "mod existing;\n\nfn moved() -> u32 {\n    1\n}\n";
    let head_ok = "mod existing;\nmod moved;\n";
    let added = "fn moved() -> u32 {\n    1\n}\n";
    let report = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head_ok,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(report.ok, "unchanged existing mod must survive: {report:?}");
    assert_eq!(report.moved_items, 1);

    // Dropping `mod existing;` is a hard violation.
    let head_dropped = "mod moved;\n";
    let bad = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head_dropped,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(!bad.ok);
    assert!(
        bad.violations.iter().any(|v| v
            .message
            .contains("existing `mod existing;` declaration disappeared")),
        "{bad:?}"
    );

    // Changing the declaration tokens (adding an attribute) breaks the exact
    // raw-token match and is reported as a disappeared declaration.
    let head_changed = "#[cfg(feature = \"x\")]\nmod existing;\nmod moved;\n";
    let changed = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head_changed,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(!changed.ok);
    assert!(
        changed.violations.iter().any(|v| v
            .message
            .contains("existing `mod existing;` declaration disappeared")),
        "{changed:?}"
    );
}

#[test]
fn exact_mod_candidate_resolution() {
    // P1-3: layout rules for the declaring file kind.
    assert_eq!(module_directory("src/big.rs"), "src/big");
    assert_eq!(module_directory("src/lib.rs"), "src");
    assert_eq!(module_directory("src/main.rs"), "src");
    assert_eq!(module_directory("src/foo/mod.rs"), "src/foo");

    assert_eq!(
        resolve_mod_candidates("src/big.rs", "foo", None).unwrap(),
        vec![
            "src/big/foo.rs".to_string(),
            "src/big/foo/mod.rs".to_string()
        ]
    );
    assert_eq!(
        resolve_mod_candidates("src/lib.rs", "foo", None).unwrap(),
        vec!["src/foo.rs".to_string(), "src/foo/mod.rs".to_string()]
    );
    assert_eq!(
        resolve_mod_candidates("src/foo/mod.rs", "bar", None).unwrap(),
        vec![
            "src/foo/bar.rs".to_string(),
            "src/foo/bar/mod.rs".to_string()
        ]
    );
    assert_eq!(
        resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("custom/foo.rs")).unwrap(),
        // An explicit `#[path]` is relative to the declaring file's parent
        // directory (`crates/demo/src`), not the implicit module directory
        // (`crates/demo/src/big`).
        vec!["crates/demo/src/custom/foo.rs".to_string()]
    );
    // A `#[path]` that lexically escapes the repository root is rejected.
    assert!(resolve_mod_candidates("src/lib.rs", "foo", Some("../../../etc/passwd")).is_err());

    let base = "mod foo {\n    pub fn hello() -> u32 { 1 }\n}\n";
    let head = "mod foo;\n";
    let body = "pub fn hello() -> u32 { 1 }\n";

    // Suffix attack: `notfoo.rs` / `xfoo.rs` must never satisfy `mod foo;`.
    let attack = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/notfoo.rs", body)],
    );
    assert!(!attack.ok);
    assert!(
        attack.violations.iter().any(
            |v| v.message.contains("missing added module file") && v.message.contains("foo.rs")
        ),
        "{attack:?}"
    );
    let decoy = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/xfoo.rs", body)],
    );
    assert!(
        !decoy.ok,
        "suffix-similar path must not resolve mod foo: {decoy:?}"
    );

    // Exact default candidate `<dir>/foo.rs` accepts.
    let ok_flat = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/foo.rs", body)],
    );
    assert!(ok_flat.ok, "{ok_flat:?}");
    assert_eq!(ok_flat.moved_items, 1);

    // Exact default candidate `<dir>/foo/mod.rs` accepts.
    let ok_mod = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/foo/mod.rs", body)],
    );
    assert!(ok_mod.ok, "{ok_mod:?}");

    // Explicit `#[path = "custom/foo.rs"]` resolves relative to the declaring
    // file's parent (`crates/demo/src`), so the added file must sit there.
    let head_path = "#[path = \"custom/foo.rs\"]\nmod foo;\n";
    let ok_path = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head_path,
        &[("crates/demo/src/custom/foo.rs", body)],
    );
    assert!(ok_path.ok, "{ok_path:?}");
}

#[test]
fn closure_brace_normalization_ast_driven() {
    // P1-4 positive: a closure whose body is a single bare expression block
    // (`|| { "hello".len() }`) normalizes identically to the unbraced spelling
    // (`|| "hello".len()`) after the move.
    let base = "pub fn moved() -> usize {\n    let f = || { \"hello\".len() };\n    f()\n}\n";
    let head = "mod moved;\n";
    let added = "pub fn moved() -> usize {\n    let f = || \"hello\".len();\n    f()\n}\n";
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/moved.rs", added)],
    );
    assert!(
        report.ok,
        "AST closure-brace elision should accept the symmetric spelling: {report:?}"
    );
    assert_eq!(report.moved_items, 1);

    // Attack: braces inside an opaque macro argument (`m!(| { 1 })`) are not
    // parsed as an `ExprClosure` block and must NOT be elided; the token
    // difference against `m!(| 1)` is a real violation.
    let attack_base = "fn attack() {\n    let _ = m!(| { 1 });\n}\n";
    let attack_head = "mod attack;\n";
    let attack_added = "pub(super) fn attack() {\n    let _ = m!(| 1);\n}\n";
    let bad = verify_pure_move(
        "crates/demo/src/big.rs",
        attack_base,
        attack_head,
        &[("crates/demo/src/big/attack.rs", attack_added)],
    );
    assert!(!bad.ok);
    assert!(
        bad.violations
            .iter()
            .any(|v| v.message.contains("not found verbatim")),
        "macro-opaque braces must not be normalized away: {bad:?}"
    );
}

#[test]
fn file_inner_attr_policy() {
    // P1-5: changing the declared file's non-doc inner attributes fails.
    let base = "//! demo module\n\npub fn hello() -> u32 { 1 }\n";
    let head_with_attr = "#![cfg(any())]\n//! demo module\n\npub fn hello() -> u32 { 1 }\n";
    let changed = verify_pure_move("crates/demo/src/lib.rs", base, head_with_attr, &[]);
    assert!(!changed.ok);
    assert!(
        changed
            .violations
            .iter()
            .any(|v| v.message.contains("file-level inner attributes changed")),
        "{changed:?}"
    );

    // A newly added file carrying a non-doc inner attribute is rejected.
    let base_split = "pub fn moved() -> u32 { 1 }\n";
    let head_split = "mod moved;\n";
    let added_with_allow = "#![allow(dead_code)]\npub fn moved() -> u32 { 1 }\n";
    let smuggled = verify_pure_move(
        "crates/demo/src/lib.rs",
        base_split,
        head_split,
        &[("crates/demo/src/moved.rs", added_with_allow)],
    );
    assert!(!smuggled.ok);
    assert!(
        smuggled.violations.iter().any(|v| v
            .message
            .contains("added file carries file-level inner attribute")),
        "{smuggled:?}"
    );

    // Doc-only inner comments on the added file are ignored and the split is
    // accepted.
    let added_docs = "//! moved module documentation\n\npub fn moved() -> u32 { 1 }\n";
    let clean = verify_pure_move(
        "crates/demo/src/lib.rs",
        base_split,
        head_split,
        &[("crates/demo/src/moved.rs", added_docs)],
    );
    assert!(clean.ok, "doc-only inner attrs must be ignored: {clean:?}");
    assert_eq!(clean.moved_items, 1);

    // Direct signature semantics: non-doc attrs are captured, doc attrs skipped.
    let sig = file_inner_attr_signature("#![cfg(any())]\n//! doc\npub fn x() {}\n").unwrap();
    assert_eq!(sig.len(), 1, "{sig:?}");
    assert!(sig[0].contains("cfg"));
    let doc_only =
        file_inner_attr_signature("//! only inner docs\n/// outer doc on item\npub fn x() {}\n")
            .unwrap();
    assert!(doc_only.is_empty(), "{doc_only:?}");
}

#[test]
fn core_purity_alias_map_catches_aliased_std_modules() {
    // P2-4: single-level `use std::<sub>` aliases (including `as` renames and
    // brace groups) must resolve qualified calls to their canonical std path.
    let src = r#"
        use std::fs;
        use std::fs as sfs;
        use std::{net, process};

        pub fn io() {
            let _ = fs::read_to_string("a");
            let _ = sfs::write("b", b"x");
            let _ = net::TcpStream::connect("127.0.0.1:80");
            let _ = process::exit(0);
        }
    "#;
    let diags = audit_core_purity("crates/spawn-core/src/alias_demo.rs", src);
    assert_eq!(
        diags.len(),
        8,
        "four import + four call diagnostics expected: {diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.message.contains("import `std::fs`")),
        "{diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.message.contains("path `std::fs`")),
        "both `fs::` and `sfs::` calls canonicalize to std::fs: {diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.message.contains("path `std::net`")),
        "{diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("path `std::process`")),
        "{diags:?}"
    );
    assert!(diags.iter().all(|d| d.kind == CheckKind::ImpureCoreIo));
}

#[test]
fn typed_wild_swallowed_and_side_effecting_assert_ne() {
    // P2-5: `let _: Result<(), Error> = verify();` must be recognized as a
    // swallowed result through the type-ascribed wildcard pattern.
    let swallowed = r"
        #[test]
        fn discards_typed_result() {
            let _: Result<(), Error> = verify();
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", swallowed);
    assert!(
        diags.iter().any(|d| d.kind == CheckKind::SwallowedResult),
        "typed wild binding must be unwrapped to Pat::Wild: {diags:?}"
    );
    assert!(
        !diags.iter().any(|d| d.kind == CheckKind::NoAssertions),
        "the swallowed call is reported as SwallowedResult: {diags:?}"
    );

    // `assert_ne!(iter.next(), iter.next())` compares two side-effecting
    // values and is a meaningful assertion, never a tautology.
    let side_effects = r"
        #[test]
        fn iterators_may_differ() {
            let mut iter = vec![1, 2].into_iter();
            assert_ne!(iter.next(), iter.next());
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", side_effects);
    assert!(
        !diags
            .iter()
            .any(|d| d.kind == CheckKind::TautologicalAssertion),
        "side-effecting operands must pass the purity gate: {diags:?}"
    );
    assert!(
        diags.is_empty(),
        "meaningful assert_ne should be clean: {diags:?}"
    );

    // Codex High R3 P2-8: identical VARIABLE operands are not provably
    // deterministic/reflexive (`x` could be a non-reflexive or overloaded
    // value), so `assert_ne!(x, x)` / `assert_eq!(x, x)` are meaningful
    // assertions and produce no diagnostics at all. The strict literal table
    // is covered by `r3_tautological_assertion_strict_determinism_table`.
    let taut_ne = r"
        #[test]
        fn same_value_ne() {
            let x = 5;
            assert_ne!(x, x);
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", taut_ne);
    assert!(
        !diags
            .iter()
            .any(|d| d.kind == CheckKind::TautologicalAssertion),
        "variable operands must not be tautological: {diags:?}"
    );
    assert!(
        diags.is_empty(),
        "meaningful assert_ne on a variable is clean: {diags:?}"
    );

    let taut_eq = r"
        #[test]
        fn same_value_eq() {
            let x = 5;
            assert_eq!(x, x);
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", taut_eq);
    assert!(
        !diags
            .iter()
            .any(|d| d.kind == CheckKind::TautologicalAssertion),
        "variable operands must not be tautological: {diags:?}"
    );
    assert!(
        diags.is_empty(),
        "meaningful assert_eq on a variable is clean: {diags:?}"
    );
}

// ---------------------------------------------------------------------------
// Codex High R2 regression suite (P1-1..P1-7 / P2-1..P2-6).
// ---------------------------------------------------------------------------

#[test]
fn r2_root_forbid_only_unconditional_and_submodule_mode() {
    // P2-2: the unconditional root marker is enforced only in Root mode and
    // only as a direct, exact `#![forbid(unsafe_code)]` on the file root.
    let exact_root = "#![forbid(unsafe_code)]\npub fn f() {}\n";
    assert!(audit_rust_lints("crates/demo/src/lib.rs", exact_root, LintAuditMode::Root).is_empty());

    let missing = "pub fn f() {}\n";
    let diags = audit_rust_lints("crates/demo/src/lib.rs", missing, LintAuditMode::Root);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].kind, CheckKind::MissingForbidUnsafe);
    assert!(
        diags[0]
            .message
            .contains("crate root must declare an unconditional top-level"),
        "{diags:?}"
    );

    // A cfg_attr-wrapped forbid is conditional and does not satisfy the marker.
    let cfg_wrapped = "#![cfg_attr(unix, forbid(unsafe_code))]\npub fn f() {}\n";
    let diags = audit_rust_lints("crates/demo/src/lib.rs", cfg_wrapped, LintAuditMode::Root);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::MissingForbidUnsafe),
        "conditional root forbid must not count: {diags:?}"
    );

    // A forbid nested inside an inline module is not a crate-root marker.
    let nested = "pub mod inner {\n    #![forbid(unsafe_code)]\n    pub fn g() {}\n}\n";
    let diags = audit_rust_lints("crates/demo/src/lib.rs", nested, LintAuditMode::Root);
    assert!(
        diags
            .iter()
            .any(|d| d.kind == CheckKind::MissingForbidUnsafe),
        "nested forbid must not satisfy the root marker: {diags:?}"
    );

    // Submodule mode never demands the root marker ...
    let sub_clean = "pub fn f() {}\n";
    assert!(
        audit_rust_lints(
            "crates/demo/src/sub.rs",
            sub_clean,
            LintAuditMode::Submodule
        )
        .is_empty()
    );
    // ... but still enforces the disallowed-allow relaxation policy.
    let sub_allow = "#![allow(dead_code)]\npub fn f() {}\n";
    let diags = audit_rust_lints(
        "crates/demo/src/sub.rs",
        sub_allow,
        LintAuditMode::Submodule,
    );
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].kind, CheckKind::DisallowedCrateAllow);

    // A root carrying both the exact marker and a disallowed allow reports
    // only the relaxation (the marker itself is satisfied).
    let root_allow = "#![forbid(unsafe_code)]\n#![allow(dead_code)]\npub fn f() {}\n";
    let diags = audit_rust_lints("crates/demo/src/lib.rs", root_allow, LintAuditMode::Root);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].kind, CheckKind::DisallowedCrateAllow);
}

#[test]
fn r2_underscore_proc_macro_manifest_flagged() {
    // P2-3: the legacy underscore spelling `lib.proc_macro = true` is the
    // same build-time target switch as the canonical hyphenated key.
    let underscore = "[package]\nname = \"pm\"\n\n[lib]\nproc_macro = true\n";
    let diags = audit_cargo_manifest("crates/pm/Cargo.toml", underscore, true);
    assert!(
        diags.iter().any(|d| d.kind == CheckKind::BuildTimeConfig
            && d.message.contains("`[lib] proc_macro = true`")),
        "underscore proc_macro key must be flagged: {diags:?}"
    );

    // Both spellings set simultaneously produce two distinct findings.
    let both = "[package]\nname = \"pm\"\n\n[lib]\nproc-macro = true\nproc_macro = true\n";
    let diags = audit_cargo_manifest("crates/pm/Cargo.toml", both, true);
    let build_diags: Vec<_> = diags
        .iter()
        .filter(|d| d.kind == CheckKind::BuildTimeConfig)
        .collect();
    assert_eq!(build_diags.len(), 2, "{diags:?}");
    assert!(
        build_diags
            .iter()
            .any(|d| d.message.contains("`[lib] proc-macro = true`")),
        "{build_diags:?}"
    );
    assert!(
        build_diags
            .iter()
            .any(|d| d.message.contains("`[lib] proc_macro = true`")),
        "{build_diags:?}"
    );

    // An explicit `= false` is not a proc-macro target switch.
    let disabled =
        "[package]\nname = \"pm\"\n\n[lib]\nproc_macro = false\n\n[lints]\nworkspace = true\n";
    let diags = audit_cargo_manifest("crates/pm/Cargo.toml", disabled, true);
    assert!(
        !diags
            .iter()
            .any(|d| d.kind == CheckKind::BuildTimeConfig && d.message.contains("proc_macro")),
        "proc_macro = false must not be flagged: {diags:?}"
    );
}

#[test]
fn r2_raw_diff_rejects_non_utf8_paths() {
    // P1-3: a non-UTF-8 path in the NUL wire stream is a fail-closed error;
    // lossy replacement could alias a different repository path.
    let bad_path = b":100644 100644 abcdef0 1234567 A\0crates/demo/src/\xff.rs\0";
    assert!(parse_raw_diff_z(bad_path).is_err());

    // Invalid UTF-8 inside the header bytes is rejected as well.
    let bad_header = b":100644 \xff 100644 a b A\0x.rs\0";
    assert!(parse_raw_diff_z(bad_header).is_err());

    // Well-formed records still parse with the strict decoder.
    let ok = b":100644 100644 a b A\0crates/demo/src/ok.rs\0";
    let records = parse_raw_diff_z(ok).expect("ascii record parses");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].path, "crates/demo/src/ok.rs");
}

#[test]
fn r2_ls_tree_mode_parser_gates_symlinks_and_gitlinks() {
    // P1-3: `git ls-tree -z` records use `<mode> <type> <oid>\t<path>\0`.
    let wire = b"100644 blob aaa\tcrates/demo/src/lib.rs\0\
                 120000 blob bbb\tcrates/demo/src/link.rs\0\
                 160000 commit ccc\tcrates/demo/submodule\0\
                 100755 blob ddd\tcrates/demo/bin/tool.rs\0";
    let entries = parse_ls_tree_modes(wire).expect("ls-tree records parse");
    assert_eq!(entries.len(), 4, "{entries:?}");
    assert_eq!(entries[0].mode, "100644");
    assert_eq!(entries[0].path, "crates/demo/src/lib.rs");
    assert_eq!(entries[1].mode, "120000");
    assert_eq!(entries[2].mode, "160000");
    assert_eq!(entries[3].mode, "100755");
    // The CLI mode gate accepts only regular/absent modes.
    assert!(is_regular_diff_mode(&entries[0].mode));
    assert!(is_regular_diff_mode(&entries[3].mode));
    assert!(!is_regular_diff_mode(&entries[1].mode));
    assert!(!is_regular_diff_mode(&entries[2].mode));

    // A record without the TAB separator is malformed.
    assert!(parse_ls_tree_modes(b"100644 blob aaa crates/demo/src/lib.rs\0").is_err());
    // Non-UTF-8 output is a hard parse error.
    assert!(parse_ls_tree_modes(b"100644 blob aaa\tcrates/\xff.rs\0").is_err());
}

#[test]
fn r2_module_directory_covers_every_cargo_target_root() {
    // P1-4 / Codex High R3 P1-5: rustc module roots for lib/main/bin/test/
    // example/bench targets. Only the EXACT target-root spellings are roots;
    // a nested `main.rs`/`lib.rs` is an ordinary module file named `main`/`lib`.
    assert_eq!(module_directory("lib.rs"), "");
    assert_eq!(module_directory("main.rs"), "");
    assert_eq!(module_directory("src/lib.rs"), "src");
    assert_eq!(module_directory("src/main.rs"), "src");
    assert_eq!(module_directory("src/bin/tool.rs"), "src/bin");
    // R3 correction: `src/bin/tool/main.rs` is the nested module file
    // `src/bin/tool/main.rs`, so its children live under `src/bin/tool/main/`.
    assert_eq!(
        module_directory("src/bin/tool/main.rs"),
        "src/bin/tool/main"
    );
    assert_eq!(module_directory("src/sub/main.rs"), "src/sub/main");
    assert_eq!(module_directory("src/sub/lib.rs"), "src/sub/lib");
    assert_eq!(module_directory("tests/common.rs"), "tests");
    assert_eq!(module_directory("examples/demo.rs"), "examples");
    assert_eq!(module_directory("benches/bench.rs"), "benches");
    assert_eq!(module_directory("src/foo/mod.rs"), "src/foo");
    assert_eq!(module_directory("src/big.rs"), "src/big");

    // A binary target file resolves child modules inside `src/bin`.
    assert_eq!(
        resolve_mod_candidates("src/bin/tool.rs", "helper", None).unwrap(),
        vec![
            "src/bin/helper.rs".to_string(),
            "src/bin/helper/mod.rs".to_string()
        ]
    );
    // Integration-test roots resolve sibling test-support modules.
    assert_eq!(
        resolve_mod_candidates("tests/alpha.rs", "common", None).unwrap(),
        vec![
            "tests/common.rs".to_string(),
            "tests/common/mod.rs".to_string()
        ]
    );
}

#[test]
fn r2_path_attr_rejects_unsafe_values_and_cfg_attr_redirect() {
    // P1-4: explicit `#[path]` values must be safe relative paths.
    assert!(resolve_mod_candidates("src/lib.rs", "foo", Some("/etc/passwd")).is_err());
    assert!(resolve_mod_candidates("src/lib.rs", "foo", Some("C:\\Windows\\x.rs")).is_err());
    assert!(resolve_mod_candidates("src/lib.rs", "foo", Some("")).is_err());
    assert!(resolve_mod_candidates("src/lib.rs", "foo", Some("a//b.rs")).is_err());
    assert!(resolve_mod_candidates("src/lib.rs", "foo", Some("../x.rs")).is_err());
    // Backslashes are normalized as separators and safe relative paths join
    // to the declaring file's parent directory.
    assert_eq!(
        resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("custom\\foo.rs")).unwrap(),
        vec!["crates/demo/src/custom/foo.rs".to_string()]
    );

    // A conditional `#[cfg_attr(..., path = ...)]` module redirect is rejected
    // on the head endpoint even when the eventual file exists.
    let base = "mod foo {\n    pub fn hello() -> u32 { 1 }\n}\n";
    let head_cfg = "#[cfg_attr(unix, path = \"custom/foo.rs\")]\nmod foo;\n";
    let body = "pub fn hello() -> u32 { 1 }\n";
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head_cfg,
        &[("crates/demo/src/custom/foo.rs", body)],
    );
    assert!(!report.ok, "{report:?}");
    assert!(
        report.violations.iter().any(|v| v
            .message
            .contains("conditional module-path hijacks are rejected")),
        "cfg_attr path redirect must be a violation: {report:?}"
    );
}

#[test]
fn r2_macro_token_trailing_comma_and_spacing_preserved() {
    // P1-5: opaque macro TokenStreams get an injective raw encoding so token
    // edits inside macro arguments cannot be normalized away.
    let head = "mod moved;\n";

    // (a) A trailing comma inside macro args is significant: `m!(x,)` != `m!(x)`.
    let base_comma = r"fn moved() {
    let _ = m!(x,);
}
";
    let added_no_comma = r"pub(super) fn moved() {
    let _ = m!(x);
}
";
    let bad_comma = verify_pure_move(
        "crates/demo/src/big.rs",
        base_comma,
        head,
        &[("crates/demo/src/big/moved.rs", added_no_comma)],
    );
    assert!(
        !bad_comma.ok,
        "macro trailing comma must be preserved: {bad_comma:?}"
    );
    assert!(
        bad_comma
            .violations
            .iter()
            .any(|v| v.message.contains("not found verbatim")),
        "{bad_comma:?}"
    );

    // Identical macro text (trailing comma included) is a valid visibility
    // promotion move.
    let added_comma = r"pub(super) fn moved() {
    let _ = m!(x,);
}
";
    let ok_comma = verify_pure_move(
        "crates/demo/src/big.rs",
        base_comma,
        head,
        &[("crates/demo/src/big/moved.rs", added_comma)],
    );
    assert!(
        ok_comma.ok,
        "identical macro tokens must match: {ok_comma:?}"
    );

    // (b) Punct spacing is significant: `m!(+ +)` (two Alone puncts) differs
    // from `m!(++)` (a Joint/Alone pair).
    let base_spaced = r"fn moved() {
    let _ = m!(+ +);
}
";
    let added_joint = r"pub(super) fn moved() {
    let _ = m!(++);
}
";
    let bad_spacing = verify_pure_move(
        "crates/demo/src/big.rs",
        base_spaced,
        head,
        &[("crates/demo/src/big/moved.rs", added_joint)],
    );
    assert!(
        !bad_spacing.ok,
        "punct spacing must be preserved: {bad_spacing:?}"
    );
    assert!(
        bad_spacing
            .violations
            .iter()
            .any(|v| v.message.contains("not found verbatim")),
        "{bad_spacing:?}"
    );

    // The same spaced spelling on both sides is accepted.
    let added_spaced = r"pub(super) fn moved() {
    let _ = m!(+ +);
}
";
    let ok_spacing = verify_pure_move(
        "crates/demo/src/big.rs",
        base_spaced,
        head,
        &[("crates/demo/src/big/moved.rs", added_spaced)],
    );
    assert!(
        ok_spacing.ok,
        "identical spacing must match: {ok_spacing:?}"
    );
}

#[test]
fn r2_inner_attr_literal_spaces_preserved() {
    // P1-6: inter-token whitespace is normalized but whitespace INSIDE string
    // literals is preserved, so `"a b"` and `"a  b"` are distinct signatures.
    let one =
        file_inner_attr_signature("#![cfg(foo = \"a b\")]\npub fn x() {}\n").expect("valid source");
    let two = file_inner_attr_signature("#![cfg(foo = \"a  b\")]\npub fn x() {}\n")
        .expect("valid source");
    assert_eq!(one.len(), 1, "{one:?}");
    assert_eq!(two.len(), 1, "{two:?}");
    assert_ne!(one, two, "literal internal spaces must not be collapsed");
    assert!(two[0].contains("a  b"), "literal text preserved: {two:?}");
}

const R2_INLINE_BASE: &str = r"
#[cfg(test)]
mod tests {
    #![allow(dead_code)]

    mod child;

    pub fn answer() -> u32 {
        child::value()
    }
}
";

const R2_INLINE_HEAD: &str = "#[cfg(test)]\nmod tests;\n";

const R2_INLINE_TARGET: &str = r"
#![allow(dead_code)]

mod child;

pub fn answer() -> u32 {
    child::value()
}
";

#[test]
fn r2_externalized_inline_mod_matches_header_inner_and_children() {
    // P1-6 positive: an inline module carrying an outer `#[cfg(test)]`, a
    // non-doc inner attribute, and an out-of-line child declaration is
    // externalized to the exact rustc-resolved file with all three preserved.
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        R2_INLINE_BASE,
        R2_INLINE_HEAD,
        &[("crates/demo/src/big/tests.rs", R2_INLINE_TARGET)],
    );
    assert!(
        report.ok,
        "full inline-module externalization must pass: {report:?}"
    );
    assert_eq!(report.moved_items, 1);
    assert!(
        report.flags.is_empty(),
        "unexpected advisory flags: {report:?}"
    );
}

#[test]
fn r2_externalized_inline_mod_rejects_header_inner_child_drift() {
    // P1-6 negatives: each preserved layer is independently enforced.
    // (a) Outer header drift: an extra outer attribute on the head decl.
    let head_header_drift = "#[cfg(feature = \"x\")]\n#[cfg(test)]\nmod tests;\n";
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        R2_INLINE_BASE,
        head_header_drift,
        &[("crates/demo/src/big/tests.rs", R2_INLINE_TARGET)],
    );
    assert!(!report.ok);
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.message.contains("outer header changed")),
        "outer header drift must be reported: {report:?}"
    );

    // (b) Inner attribute drift: the target file relaxes a different lint.
    let target_inner_drift = r"
#![allow(unused)]

mod child;

pub fn answer() -> u32 {
    child::value()
}
";
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        R2_INLINE_BASE,
        R2_INLINE_HEAD,
        &[("crates/demo/src/big/tests.rs", target_inner_drift)],
    );
    assert!(!report.ok);
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.message.contains("inner attributes of externalized")),
        "inner attr drift must be reported: {report:?}"
    );

    // (c) Child declaration drift: the out-of-line `mod child;` is dropped.
    let target_child_drift = r"
#![allow(dead_code)]

pub fn answer() -> u32 {
    child::value()
}
";
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        R2_INLINE_BASE,
        R2_INLINE_HEAD,
        &[("crates/demo/src/big/tests.rs", target_child_drift)],
    );
    assert!(!report.ok);
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.message.contains("out-of-line child module declaration")),
        "child mod drift must be reported: {report:?}"
    );
}

#[test]
fn r2_duplicate_cfg_mod_decls_multiset_survive_split() {
    // P2-1: same-named `mod platform;` declarations under mutually exclusive
    // cfg predicates are an ordered multiset, not a name-keyed map.
    let base = r"
#[cfg(unix)]
mod platform;
#[cfg(not(unix))]
mod platform;

fn moved() -> u32 {
    1
}
";
    let head_ok = r"
#[cfg(unix)]
mod platform;
#[cfg(not(unix))]
mod platform;
mod moved;
";
    let added = "fn moved() -> u32 {\n    1\n}\n";
    let report = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head_ok,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(
        report.ok,
        "duplicate cfg mod decls must survive: {report:?}"
    );
    assert_eq!(report.moved_items, 1);

    // Dropping one cfg-gated duplicate is a disappeared-declaration violation.
    let head_dropped = r"
#[cfg(unix)]
mod platform;
mod moved;
";
    let bad = verify_pure_move(
        "crates/demo/src/lib.rs",
        base,
        head_dropped,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(!bad.ok);
    assert!(
        bad.violations.iter().any(|v| v
            .message
            .contains("existing `mod platform;` declaration disappeared")),
        "{bad:?}"
    );
}

#[test]
fn r2_macro_rules_boundary_order_enforced() {
    // P1-7: a kept item moved across a `macro_rules!` definition changes its
    // textual-scoping rank and must be rejected.
    let base = r"
macro_rules! first {
    () => { 1 };
}

fn kept() -> u32 {
    first!()
}

macro_rules! second {
    () => { 2 };
}
";
    let head_reordered = r"
macro_rules! first {
    () => { 1 };
}

macro_rules! second {
    () => { 2 };
}

fn kept() -> u32 {
    first!()
}
";
    let bad = verify_pure_move("crates/demo/src/lib.rs", base, head_reordered, &[]);
    assert!(!bad.ok);
    assert!(
        bad.violations
            .iter()
            .any(|v| v.message.contains("crossed a `macro_rules!` boundary")),
        "rank crossing must be flagged: {bad:?}"
    );

    // Preserving the original order keeps every rank equal and is clean.
    let ok = verify_pure_move("crates/demo/src/lib.rs", base, base, &[]);
    assert!(
        !ok.violations
            .iter()
            .any(|v| v.message.contains("macro_rules! boundary")),
        "unchanged order must not trip the boundary rule: {ok:?}"
    );
}

#[test]
fn r2_glob_io_imports_flagged_and_alias_scoped_per_module() {
    // P2-4: glob imports under forbidden IO submodules are themselves
    // violations, for all four canonical std submodules.
    let globs = r"
use std::fs::*;
use std::net::*;
use std::process::*;
use std::env::*;
";
    let diags = audit_core_purity("crates/spawn-core/src/glob_demo.rs", globs);
    assert_eq!(diags.len(), 4, "{diags:?}");
    assert!(diags.iter().all(|d| d.kind == CheckKind::ImpureCoreIo));
    for canonical in ["std::fs", "std::net", "std::process", "std::env"] {
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("glob import") && d.message.contains(canonical)),
            "glob import {canonical} must be flagged: {diags:?}"
        );
    }

    // Alias bindings are scoped to the module that declares the `use`: the
    // `fs` alias inside `mod a` must not resolve the bare `fs::write` in
    // sibling `mod b`. Exactly the import and the in-scope call are flagged.
    let scoped = r#"
mod a {
    use std::fs;
    pub fn write_a() {
        let _ = fs::write("a", b"x");
    }
}
mod b {
    pub fn write_b() {
        let _ = fs::write("b", b"x");
    }
}
"#;
    let diags = audit_core_purity("crates/spawn-core/src/scope_demo.rs", scoped);
    assert_eq!(diags.len(), 2, "per-module alias scoping: {diags:?}");
    assert!(
        diags.iter().any(|d| d.message.contains("import `std::fs`")),
        "{diags:?}"
    );
    let path_diags: Vec<_> = diags
        .iter()
        .filter(|d| d.message.contains("path `std::fs`"))
        .collect();
    assert_eq!(path_diags.len(), 1, "only mod a's call resolves: {diags:?}");
    // The flagged call is on the `write_a` line (line 5 of the raw string).
    assert_eq!(path_diags[0].line, 5, "{path_diags:?}");
}

#[test]
fn r2_assertion_macro_in_typed_wild_visited_and_index_not_pure() {
    // P2-5: an assertion macro inside a type-ascribed wildcard initializer is
    // a real checked assertion (not a swallowed result), and indexing is not
    // a pure operand, so `assert_ne!(a[0], a[0])` is meaningful and clean.
    let typed_index = r"
        #[test]
        fn typed_wild_assert_ne_index() {
            let _: () = assert_ne!(a[0], a[0]);
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", typed_index);
    assert!(
        diags.is_empty(),
        "assert_ne on indexes must be clean: {diags:?}"
    );

    // An untyped wildcard wrapping a plain `assert!` is likewise visited.
    let wild_assert = r"
        #[test]
        fn wild_assert_call() {
            let _ = assert!(check_value());
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", wild_assert);
    assert!(
        diags.is_empty(),
        "wildcard-wrapped assert must count: {diags:?}"
    );

    // The same indexed operands outside an assertion remain impure for the
    // tautology gate: identical indexing is never a provable tautology.
    let taut_index = r"
        #[test]
        fn same_index_ne() {
            let mut a = vec![1, 2];
            assert_ne!(a[0], a[0]);
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", taut_index);
    assert!(
        !diags
            .iter()
            .any(|d| d.kind == CheckKind::TautologicalAssertion),
        "indexing must not be treated as a pure tautology: {diags:?}"
    );
    assert!(
        diags.iter().all(|d| d.kind != CheckKind::NoAssertions),
        "the assert_ne still counts as a check: {diags:?}"
    );
}

// ---------------------------------------------------------------------------
// Codex High R3 regression suite (9 P1 + 8 P2 findings on PR #409).
// ---------------------------------------------------------------------------

/// Parse an `git ls-tree -z` mode wire and index it as `path -> mode`.
fn r3_mode_map(wire: &[u8]) -> BTreeMap<String, String> {
    tree_mode_map(&parse_ls_tree_modes(wire).expect("ls-tree mode wire parses"))
}

/// Build a `git ls-tree -z` mode wire (`<mode> blob <oid>\t<path>\0`) from
/// `(mode, path)` records using a fixed object-id placeholder.
fn r3_ls_wire(records: &[(&str, &str)], oid: &str) -> String {
    let mut wire = String::new();
    for (mode, path) in records {
        let _ = write!(wire, "{mode} blob {oid}\t{path}\0");
    }
    wire
}

/// Assert that an explicit-path endpoint check returns no violation message.
fn r3_endpoint_ok(
    base: &BTreeMap<String, String>,
    head: &BTreeMap<String, String>,
    path: &str,
    role: ExplicitPathRole,
) {
    assert!(
        check_explicit_path_endpoint(path, role, base, head).is_none(),
        "endpoint `{path}` with role {role:?} must pass"
    );
}

/// Assert that an explicit-path endpoint check fails and its message contains
/// every expected fragment.
fn r3_endpoint_message(
    base: &BTreeMap<String, String>,
    head: &BTreeMap<String, String>,
    path: &str,
    role: ExplicitPathRole,
    expected: &[&str],
) {
    let message = check_explicit_path_endpoint(path, role, base, head)
        .expect("endpoint must produce a violation");
    for fragment in expected {
        assert!(
            message.contains(fragment),
            "endpoint `{path}` message {message:?} missing fragment `{fragment}`"
        );
    }
}

/// Run the test-audit tautology gate over a single assertion fragment wrapped
/// in a minimal `#[test]` function, returning only tautology messages.
fn r3_taut_messages(fragment: &str) -> Vec<String> {
    let source = format!("#[test]\nfn r3_taut_case() {{\n    {fragment}\n}}\n");
    audit_rust_tests("crates/spawn-check/tests/r3_taut.rs", &source)
        .into_iter()
        .filter(|d| d.kind == CheckKind::TautologicalAssertion)
        .map(|d| d.message)
        .collect()
}

#[test]
fn r3_module_table_whitespace_path_and_ambiguous_layout() {
    // P1-5: the exact Cargo-target-root table, including the R3 correction
    // that nested `main.rs`/`lib.rs` are ordinary module files.
    assert_eq!(module_directory("lib.rs"), "");
    assert_eq!(module_directory("main.rs"), "");
    assert_eq!(module_directory("src/lib.rs"), "src");
    assert_eq!(module_directory("src/main.rs"), "src");
    assert_eq!(module_directory("src/bin/tool.rs"), "src/bin");
    assert_eq!(module_directory("tests/alpha.rs"), "tests");
    assert_eq!(module_directory("examples/demo.rs"), "examples");
    assert_eq!(module_directory("benches/bench.rs"), "benches");
    assert_eq!(module_directory("src/foo/mod.rs"), "src/foo");
    assert_eq!(module_directory("src/sub/main.rs"), "src/sub/main");
    assert_eq!(module_directory("src/sub/lib.rs"), "src/sub/lib");
    assert_eq!(module_directory("src/sub/big.rs"), "src/sub/big");
    assert_eq!(
        module_directory("src/bin/tool/main.rs"),
        "src/bin/tool/main"
    );

    // A raw `#[path = " foo.rs "]` value keeps its spaces verbatim; it must
    // never be trimmed/canonicalized into `foo.rs`.
    let spaced = resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some(" foo.rs "))
        .expect("whitespace path is a valid relative path");
    assert_eq!(spaced, vec!["crates/demo/src/ foo.rs ".to_string()]);
    let plain = resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("foo.rs"))
        .expect("plain path is valid");
    assert_eq!(plain, vec!["crates/demo/src/foo.rs".to_string()]);

    // Fail-closed explicit-path values.
    assert!(resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("\0.rs")).is_err());
    assert!(resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("C:\\x.rs")).is_err());
    assert!(resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("/etc/passwd")).is_err());
    assert!(resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("../x.rs")).is_err());
    assert!(resolve_mod_candidates("crates/demo/src/big.rs", "foo", Some("a//b.rs")).is_err());

    // Ambiguous head layout: both `dir/name.rs` and `dir/name/mod.rs`.
    let tree: Vec<String> = vec![
        "crates/demo/src/lib.rs".to_string(),
        "crates/demo/src/demo/foo.rs".to_string(),
        "crates/demo/src/demo/foo/mod.rs".to_string(),
    ];
    let kept = "pub fn kept() -> u32 { 1 }\n";
    let report =
        verify_pure_move_with_head_tree("crates/demo/src/lib.rs", kept, kept, &[], Some(&tree));
    assert!(!report.ok, "ambiguous layout must fail: {report:?}");
    let amb = report
        .violations
        .iter()
        .find(|v| v.message.contains("ambiguous module layout"))
        .expect("an ambiguous-layout violation must be emitted");
    assert_eq!(amb.location, "crates/demo/src/demo/foo.rs");
    assert!(
        amb.message.contains("crates/demo/src/demo/foo/mod.rs"),
        "violation must name the mod.rs sibling: {amb:?}"
    );
}

#[test]
fn r3_single_element_tuple_trailing_comma_is_significant() {
    // P1-3: `return (x,)` is a 1-element ExprTuple whose trailing comma is
    // significant; `return (x)` is an Expr::Paren and must not match.
    let head = "mod moved;\n";
    let base_return = r"fn moved() {
    let x = 1;
    return (x,);
}
";
    let added_return_no_comma = r"pub(super) fn moved() {
    let x = 1;
    return (x);
}
";
    let bad_return = verify_pure_move(
        "crates/demo/src/big.rs",
        base_return,
        head,
        &[("crates/demo/src/big/moved.rs", added_return_no_comma)],
    );
    assert!(
        !bad_return.ok,
        "tuple comma must be significant: {bad_return:?}"
    );
    assert!(
        bad_return
            .violations
            .iter()
            .any(|v| v.message.contains("not found verbatim")),
        "{bad_return:?}"
    );

    // The same distinction holds for `break` inside a loop.
    let base_break = r"fn moved() {
    let a = 1;
    let _ = loop {
        break (a,);
    };
}
";
    let added_break_no_comma = r"pub(super) fn moved() {
    let a = 1;
    let _ = loop {
        break (a);
    };
}
";
    let bad_break = verify_pure_move(
        "crates/demo/src/big.rs",
        base_break,
        head,
        &[("crates/demo/src/big/moved.rs", added_break_no_comma)],
    );
    assert!(
        !bad_break.ok,
        "break tuple comma must be significant: {bad_break:?}"
    );
    assert!(
        bad_break
            .violations
            .iter()
            .any(|v| v.message.contains("not found verbatim")),
        "{bad_break:?}"
    );

    // Identical 1-element tuple spelling (comma preserved) plus the allowed
    // `pub(super)` promotion is a clean move.
    let added_return_comma = r"pub(super) fn moved() {
    let x = 1;
    return (x,);
}
";
    let ok_one = verify_pure_move(
        "crates/demo/src/big.rs",
        base_return,
        head,
        &[("crates/demo/src/big/moved.rs", added_return_comma)],
    );
    assert!(ok_one.ok, "identical tuple comma must match: {ok_one:?}");
    assert_eq!(ok_one.moved_items, 1);

    // For MULTI-element tuples the optional trailing comma is normalized away
    // on both sides, so `(x, y)` and `(x, y,)` compare equal.
    let base_multi = r"fn moved() {
    let x = 1;
    let y = 2;
    return (x, y);
}
";
    let added_multi_trailing = r"pub(super) fn moved() {
    let x = 1;
    let y = 2;
    return (x, y,);
}
";
    let ok_multi = verify_pure_move(
        "crates/demo/src/big.rs",
        base_multi,
        head,
        &[("crates/demo/src/big/moved.rs", added_multi_trailing)],
    );
    assert!(
        ok_multi.ok,
        "multi-element trailing comma is optional: {ok_multi:?}"
    );
    assert_eq!(ok_multi.moved_items, 1);
}

#[test]
fn r3_macro_rules_matcher_trailing_comma_is_injective() {
    // P1-3: the comma inside a `macro_rules!` matcher is part of the opaque
    // macro stream and must survive normalization injectively.
    let head = "mod m;\n";
    let base_rules = "macro_rules! m { ($x:expr,) => { $x }; }\n";
    let target_no_comma = "macro_rules! m { ($x:expr) => { $x }; }\n";
    let bad = verify_pure_move(
        "crates/demo/src/big.rs",
        base_rules,
        head,
        &[("crates/demo/src/big/m.rs", target_no_comma)],
    );
    assert!(!bad.ok, "macro matcher comma must be preserved: {bad:?}");
    assert!(
        bad.violations
            .iter()
            .any(|v| v.message.contains("not found verbatim")),
        "{bad:?}"
    );

    let target_same = "macro_rules! m { ($x:expr,) => { $x }; }\n";
    let ok = verify_pure_move(
        "crates/demo/src/big.rs",
        base_rules,
        head,
        &[("crates/demo/src/big/m.rs", target_same)],
    );
    assert!(ok.ok, "identical macro_rules text must match: {ok:?}");
    assert_eq!(ok.moved_items, 1);
}

#[test]
fn r3_inline_mod_extraction_preserves_inline_use() {
    // P1-6: every non-child item inside an extracted inline module — including
    // `use super::*;` — is part of the verbatim body token stream.
    let base = r"mod tests {
    use super::*;

    #[test]
    fn answer_works() {
        assert_eq!(answer(), 42);
    }
}
";
    let head = "mod tests;\n";
    let target = r"use super::*;

#[test]
fn answer_works() {
    assert_eq!(answer(), 42);
}
";
    let ok = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/tests.rs", target)],
    );
    assert!(ok.ok, "inline `use super::*;` must be preserved: {ok:?}");
    assert_eq!(ok.moved_items, 1);

    // Mutating the inline use (different glob target) is a hard token mismatch.
    let mutated_target = r"use super::inner::*;

#[test]
fn answer_works() {
    assert_eq!(answer(), 42);
}
";
    let bad = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/tests.rs", mutated_target)],
    );
    assert!(!bad.ok, "mutated inline use must fail: {bad:?}");
    assert!(
        bad.violations.iter().any(|v| v
            .message
            .contains("tokens of moved `mod tests` do not match")),
        "{bad:?}"
    );
}

#[test]
fn r3_inline_child_mods_strict_multiset_and_resolution() {
    // P1-6: the target's out-of-line child `mod` declarations must be an
    // exact 1-to-1 multiset (no extra children), and each child's resolved
    // candidate paths must not change when the extraction target is redirected
    // via `#[path]`.
    let base_tests = r"mod tests {
    use super::*;

    #[test]
    fn answer_works() {
        assert_eq!(answer(), 42);
    }
}
";
    let head_tests = "mod tests;\n";
    let target_extra_child = r"use super::*;

mod extra;

#[test]
fn answer_works() {
    assert_eq!(answer(), 42);
}
";
    let extra = verify_pure_move(
        "crates/demo/src/big.rs",
        base_tests,
        head_tests,
        &[("crates/demo/src/big/tests.rs", target_extra_child)],
    );
    assert!(!extra.ok, "an extra child mod must be rejected: {extra:?}");
    assert!(
        extra.violations.iter().any(|v| v
            .message
            .contains("extra out-of-line child module declaration `mod extra;`")),
        "{extra:?}"
    );

    // Redirecting the extracted `mod foo` to `src/other/qux.rs` via an exact
    // `#[path]` changes where its child `mod bar;` resolves.
    let base_foo = r"mod foo {
    mod bar;

    pub fn inside() -> u32 {
        bar::value()
    }
}
";
    let head_foo_redirect = "#[path = \"other/qux.rs\"]\nmod foo;\n";
    let target_qux = r"mod bar;

pub fn inside() -> u32 {
    bar::value()
}
";
    let drifted = verify_pure_move(
        "crates/demo/src/big.rs",
        base_foo,
        head_foo_redirect,
        &[("crates/demo/src/other/qux.rs", target_qux)],
    );
    assert!(!drifted.ok, "child resolution drift must fail: {drifted:?}");
    let drift_msg = drifted
        .violations
        .iter()
        .find(|v| {
            v.message
                .contains("resolution changed when inline `mod foo` moved")
        })
        .expect("child-resolution violation");
    assert!(
        drift_msg.message.contains("crates/demo/src/big/foo/bar.rs"),
        "base child candidates must be shown: {drift_msg:?}"
    );
    assert!(
        drift_msg
            .message
            .contains("crates/demo/src/other/qux/bar.rs"),
        "target child candidates must be shown: {drift_msg:?}"
    );
}

#[test]
fn r3_two_base_removals_cannot_double_consume_one_added_file() {
    // P1-7: a top-level `fn dup` and an inline `mod sub { fn dup }` are two
    // base removals; the single added `sub.rs` may be claimed by the Phase-1
    // inline module only, leaving the top-level dup unmatched.
    let base = r"fn dup() -> u32 {
    1
}

mod sub {
    fn dup() -> u32 {
        1
    }
}
";
    let head = "mod sub;\n";
    let target = "fn dup() -> u32 {\n    1\n}\n";
    let report = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head,
        &[("crates/demo/src/big/sub.rs", target)],
    );
    assert!(
        !report.ok,
        "double consumption must be impossible: {report:?}"
    );
    assert!(
        report.violations.iter().any(|v| v
            .message
            .contains("removed item `fn dup` not found verbatim")),
        "the unclaimed top-level dup must be reported: {report:?}"
    );
    assert_eq!(
        report.moved_items, 1,
        "only the Phase-1 inline mod may consume the added file: {report:?}"
    );
}

#[test]
fn r3_added_file_must_be_reachable_from_head_module_tree() {
    // P1-8: a matched added file must be reachable from the head's `mod`
    // declarations through the exact module-layout candidates.
    let base = "fn orphaned() -> u32 { 42 }\n";
    let orphan_src = "pub(super) fn orphaned() -> u32 { 42 }\n";

    // Orphan variant: head declares only `connected`; `src/orphan.rs` holds the
    // moved code but no `mod orphan;` reaches it.
    let orphan_tree: Vec<String> = vec![
        "src/lib.rs".to_string(),
        "src/connected.rs".to_string(),
        "src/orphan.rs".to_string(),
    ];
    let orphan = verify_pure_move_with_head_tree(
        "src/lib.rs",
        base,
        "mod connected;\n",
        &[("src/orphan.rs", orphan_src)],
        Some(&orphan_tree),
    );
    assert!(
        !orphan.ok,
        "orphan added file must fail reachability: {orphan:?}"
    );
    let reach = orphan
        .violations
        .iter()
        .find(|v| {
            v.message
                .contains("not reachable from the head module tree")
        })
        .expect("a reachability violation must be emitted");
    assert_eq!(reach.location, "src/orphan.rs");

    // Connected variant: `mod orphan;` resolves exactly to `src/orphan.rs`.
    let connected_tree: Vec<String> = vec!["src/lib.rs".to_string(), "src/orphan.rs".to_string()];
    let connected = verify_pure_move_with_head_tree(
        "src/lib.rs",
        base,
        "mod orphan;\n",
        &[("src/orphan.rs", orphan_src)],
        Some(&connected_tree),
    );
    assert!(
        connected.ok,
        "connected added file must pass: {connected:?}"
    );
    assert_eq!(connected.moved_items, 1);
}

#[test]
fn r3_inline_module_crossing_macro_rules_boundary_fails() {
    // P1-9 Phase 2: pairing an extracted inline `mod foo` with the head
    // `mod foo;` stub checks the macro_rules rank on both endpoints.
    let base = r"macro_rules! bar {
    () => { 1 };
}

mod foo {
    pub fn inside() -> u32 {
        1
    }
}
";
    let target = "pub fn inside() -> u32 {\n    1\n}\n";

    // Crossed head: the `mod foo;` stub sits BEFORE the `macro_rules! bar`.
    let head_crossed = r"mod foo;

macro_rules! bar {
    () => { 1 };
}
";
    let crossed = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head_crossed,
        &[("crates/demo/src/big/foo.rs", target)],
    );
    assert!(
        !crossed.ok,
        "crossing a macro boundary must fail: {crossed:?}"
    );
    assert!(
        crossed.violations.iter().any(|v| v
            .message
            .contains("inline module `foo` crossed a `macro_rules!` boundary")),
        "inline-module boundary crossing must name foo: {crossed:?}"
    );

    // Ordered head: macro first, then the `mod foo;` stub keeps rank equal.
    let head_ordered = r"macro_rules! bar {
    () => { 1 };
}

mod foo;
";
    let ordered = verify_pure_move(
        "crates/demo/src/big.rs",
        base,
        head_ordered,
        &[("crates/demo/src/big/foo.rs", target)],
    );
    assert!(ordered.ok, "same-order extraction must pass: {ordered:?}");
    assert_eq!(ordered.moved_items, 1);
}

#[test]
fn r3_duplicate_kept_items_consume_distinct_boundary_slots() {
    // P1-9 Phase 1: two identical `fn dup` items consume two distinct head
    // slots via the used-head bitmap; the second pair's rank crossing is
    // reported with the item label.
    let base = r"macro_rules! first {
    () => { 1 };
}

fn dup() -> u32 {
    1
}

macro_rules! second {
    () => { 2 };
}

fn dup() -> u32 {
    1
}
";
    let head_reordered = r"macro_rules! first {
    () => { 1 };
}

fn dup() -> u32 {
    1
}

fn dup() -> u32 {
    1
}

macro_rules! second {
    () => { 2 };
}
";
    let bad = verify_pure_move("crates/demo/src/lib.rs", base, head_reordered, &[]);
    assert!(
        !bad.ok,
        "duplicate reorder across a boundary must fail: {bad:?}"
    );
    assert!(
        bad.violations.iter().any(|v| v
            .message
            .contains("item `fn dup` crossed a `macro_rules!` boundary")),
        "the duplicate item crossing must be labeled: {bad:?}"
    );

    // Unchanged order pairs every slot at the same rank and is clean.
    let ok = verify_pure_move("crates/demo/src/lib.rs", base, base, &[]);
    assert!(
        !ok.violations
            .iter()
            .any(|v| v.message.contains("macro_rules! boundary")),
        "unchanged duplicate order must not trip the rule: {ok:?}"
    );
}

#[test]
fn r3_explicit_path_endpoint_roles_and_modes() {
    // P2-3: endpoint presence/mode enforcement per ExplicitPathRole, indexed
    // from parsed `git ls-tree -z` mode wires.
    let base_wire = r3_ls_wire(
        &[
            ("100644", "crates/demo/src/lib.rs"),
            ("100644", "crates/demo/src/existing.rs"),
            ("100644", "crates/demo/src/downgraded.rs"),
            ("100644", "crates/demo/src/already_added.rs"),
        ],
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
    );
    let head_wire = r3_ls_wire(
        &[
            ("100644", "crates/demo/src/lib.rs"),
            ("100644", "crates/demo/src/existing.rs"),
            ("120000", "crates/demo/src/downgraded.rs"),
            ("100644", "crates/demo/src/new.rs"),
            ("100644", "crates/demo/src/added_ok.rs"),
            ("120000", "crates/demo/src/added_symlink.rs"),
        ],
        "cafecafecafecafecafecafecafecafecafe",
    );
    let base = r3_mode_map(base_wire.as_bytes());
    let head = r3_mode_map(head_wire.as_bytes());

    assert!(is_regular_diff_mode("100644"));
    assert!(is_regular_diff_mode("100755"));
    assert!(is_regular_diff_mode("000000"));
    assert!(!is_regular_diff_mode("120000"));
    assert!(!is_regular_diff_mode("160000"));

    // Happy paths for all three roles.
    r3_endpoint_ok(
        &base,
        &head,
        "crates/demo/src/lib.rs",
        ExplicitPathRole::Source,
    );
    r3_endpoint_ok(
        &base,
        &head,
        "crates/demo/src/existing.rs",
        ExplicitPathRole::ExistingAllow,
    );
    r3_endpoint_ok(
        &base,
        &head,
        "crates/demo/src/new.rs",
        ExplicitPathRole::AddedAllow,
    );
    r3_endpoint_ok(
        &base,
        &head,
        "crates/demo/src/added_ok.rs",
        ExplicitPathRole::AddedAllow,
    );

    // An ExistingAllow downgraded to a symlink at head is rejected.
    r3_endpoint_message(
        &base,
        &head,
        "crates/demo/src/downgraded.rs",
        ExplicitPathRole::ExistingAllow,
        &["non-regular git mode `120000`", "head"],
    );

    // A diff-AddedAllow that already exists at base is rejected.
    r3_endpoint_message(
        &base,
        &head,
        "crates/demo/src/already_added.rs",
        ExplicitPathRole::AddedAllow,
        &["already present at base"],
    );

    // An AddedAllow that is a symlink at head is rejected.
    r3_endpoint_message(
        &base,
        &head,
        "crates/demo/src/added_symlink.rs",
        ExplicitPathRole::AddedAllow,
        &["non-regular git mode `120000`", "head"],
    );

    // A nonexistent --allow path is never silently ignored (ExistingAllow and
    // Source both require the base endpoint).
    r3_endpoint_message(
        &base,
        &head,
        "crates/demo/src/ghost.rs",
        ExplicitPathRole::ExistingAllow,
        &["missing at the base endpoint"],
    );

    // `already_added.rs` exists at base but is absent at head -> Source fails
    // at the head endpoint.
    r3_endpoint_message(
        &base,
        &head,
        "crates/demo/src/already_added.rs",
        ExplicitPathRole::Source,
        &["missing at the head endpoint"],
    );
}

#[test]
fn r3_ls_tree_name_only_z_is_strict_nul_and_utf8() {
    // P1-8 helper wire: NUL-separated names with a trailing NUL parse exactly,
    // and non-UTF-8 path bytes are rejected rather than lossily decoded.
    let names = parse_ls_tree_name_only_z(b"crates/demo/src/lib.rs\0crates/demo/src/moved.rs\0\0")
        .expect("name-only wire parses");
    assert_eq!(
        names,
        vec![
            "crates/demo/src/lib.rs".to_string(),
            "crates/demo/src/moved.rs".to_string()
        ]
    );
    assert!(parse_ls_tree_name_only_z(b"crates/demo/src/\xff.rs\0").is_err());
    assert!(parse_ls_tree_name_only_z(b"").is_ok_and(|names| names.is_empty()));
}

#[test]
fn r3_duplicate_identical_cfg_mod_decls_consume_slots_once() {
    // P2-4: two IDENTICAL `#[cfg(test)] mod m;` base declarations must not
    // both consume the single head slot; the multiplicity drop is reported.
    let base_two = r"#[cfg(test)]
mod m;

#[cfg(test)]
mod m;

fn moved() -> u32 {
    1
}
";
    let added = "fn moved() -> u32 {\n    1\n}\n";

    let head_one = "#[cfg(test)]\nmod m;\nmod moved;\n";
    let bad = verify_pure_move(
        "crates/demo/src/lib.rs",
        base_two,
        head_one,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(
        !bad.ok,
        "duplicate mod decl against one slot must fail: {bad:?}"
    );
    assert!(
        bad.violations.iter().any(|v| v
            .message
            .contains("existing `mod m;` declaration disappeared")),
        "{bad:?}"
    );
    assert_eq!(bad.moved_items, 1, "the fn move still matches: {bad:?}");

    // Two head slots for the two identical declarations plus the moved stub
    // is a clean split.
    let head_two = "#[cfg(test)]\nmod m;\n\n#[cfg(test)]\nmod m;\n\nmod moved;\n";
    let ok = verify_pure_move(
        "crates/demo/src/lib.rs",
        base_two,
        head_two,
        &[("crates/demo/src/moved.rs", added)],
    );
    assert!(ok.ok, "matching mod-decl multiset must pass: {ok:?}");
    assert_eq!(ok.moved_items, 1);
}

#[test]
fn r3_forbid_unsafe_code_requires_exact_unqualified_paths() {
    // P2-5: only the exact unqualified `#![forbid(unsafe_code)]` satisfies
    // the root marker. Qualified directive/payload spellings are decoys that
    // leave exactly one MissingForbidUnsafe and never emit an allow finding.
    let decoys = [
        "#![tool::forbid(unsafe_code)]\npub fn f() {}\n",
        "#![::forbid(unsafe_code)]\npub fn f() {}\n",
        "#![forbid(::unsafe_code)]\npub fn f() {}\n",
        "#![forbid(crate::unsafe_code)]\npub fn f() {}\n",
    ];
    for decoy in decoys {
        let diags = audit_rust_lints("crates/demo/src/lib.rs", decoy, LintAuditMode::Root);
        let missing: Vec<_> = diags
            .iter()
            .filter(|d| d.kind == CheckKind::MissingForbidUnsafe)
            .collect();
        assert_eq!(
            missing.len(),
            1,
            "decoy must not satisfy the marker: {decoy:?} -> {diags:?}"
        );
        assert!(
            diags
                .iter()
                .all(|d| d.kind != CheckKind::DisallowedCrateAllow),
            "a `forbid` decoy is not an allow relaxation: {diags:?}"
        );
    }

    let exact = "#![forbid(unsafe_code)]\npub fn f() {}\n";
    assert!(
        audit_rust_lints("crates/demo/src/lib.rs", exact, LintAuditMode::Root).is_empty(),
        "the exact marker must be accepted"
    );
}

#[test]
fn r3_std_alias_canonicalization_chained_and_clock() {
    // P2-6: alias maps track full canonical segments and resolve chained
    // `use std as s; use s::fs as myfs;` plus clock-type renames.

    // (a) Chained alias: the second import is itself a forbidden `std::fs`
    // import and the later `myfs::read_to_string` call resolves to `std::fs`.
    let chained = r#"use std as s;
use s::fs as myfs;

pub fn read_it() {
    let _ = myfs::read_to_string("x");
}
"#;
    let diags = audit_core_purity("crates/spawn-core/src/alias_chained.rs", chained);
    assert_eq!(diags.len(), 2, "chained alias import + call: {diags:?}");
    assert!(
        diags.iter().all(|d| d.kind == CheckKind::ImpureCoreIo),
        "{diags:?}"
    );
    assert!(
        diags[0].message.contains("import `std::fs`"),
        "import diag first: {diags:?}"
    );
    assert!(
        diags[1].message.contains("path `std::fs`"),
        "call diag second: {diags:?}"
    );

    // (b) `use std as s;` then a fully alias-rooted SystemTime call.
    let std_root_clock = r"use std as s;

pub fn wall() -> u128 {
    s::time::SystemTime::now()
        .duration_since(s::time::UNIX_EPOCH)
        .as_nanos()
}
";
    let diags = audit_core_purity(
        "crates/spawn-core/src/alias_std_root_clock.rs",
        std_root_clock,
    );
    assert_eq!(diags.len(), 1, "alias-rooted SystemTime::now: {diags:?}");
    assert!(diags[0].message.contains("SystemTime::now"), "{diags:?}");

    // (c) Brace renames bind full canonical clock paths.
    let brace_clocks = r"use std::time::{Instant as Clock, SystemTime as Wall};

pub fn clocks() {
    let _ = Clock::now();
    let _ = Wall::now();
}
";
    let diags = audit_core_purity("crates/spawn-core/src/alias_brace_clocks.rs", brace_clocks);
    assert_eq!(diags.len(), 2, "two renamed clock calls: {diags:?}");
    assert!(diags[0].message.contains("Instant::now"), "{diags:?}");
    assert!(diags[1].message.contains("SystemTime::now"), "{diags:?}");

    // (d) Direct submodule rename still flags both import and call.
    let direct_rename = r#"use std::fs as sfs;

pub fn write_it() {
    let _ = sfs::write("a", b"x");
}
"#;
    let diags = audit_core_purity(
        "crates/spawn-core/src/alias_direct_rename.rs",
        direct_rename,
    );
    assert_eq!(diags.len(), 2, "renamed fs import + call: {diags:?}");
    assert!(
        diags.iter().any(|d| d.message.contains("import `std::fs`")),
        "{diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.message.contains("path `std::fs`")),
        "{diags:?}"
    );
}

#[test]
fn r3_cfg_attr_test_discovery_and_uncalled_closure_exclusion() {
    // P2-7: `#[cfg_attr(cond, test)]` and qualified payloads discover tests.
    let cfg_attrs = r"
#[cfg_attr(unix, test)]
fn r3_cfg_unix_empty() {}

#[cfg_attr(all(unix, not(miri)), core::prelude::v1::test)]
fn r3_cfg_qualified_empty() {}
";
    let diags = audit_rust_tests("crates/spawn-check/tests/r3_cfg_attr.rs", cfg_attrs);
    let empty_bodies: Vec<_> = diags
        .iter()
        .filter(|d| d.kind == CheckKind::EmptyTestBody)
        .collect();
    assert_eq!(
        empty_bodies.len(),
        2,
        "both cfg_attr tests must be discovered: {diags:?}"
    );
    assert!(
        empty_bodies
            .iter()
            .any(|d| d.message.contains("r3_cfg_unix_empty")),
        "{diags:?}"
    );
    assert!(
        empty_bodies
            .iter()
            .any(|d| d.message.contains("r3_cfg_qualified_empty")),
        "{diags:?}"
    );
    assert!(
        diags.iter().all(|d| d.kind != CheckKind::ParseError),
        "cfg_attr payloads must parse: {diags:?}"
    );

    // Uncalled closures (expression and block body) never execute their
    // assertions in the enclosing test.
    let uncalled = r"
#[test]
fn r3_uncalled_expr_closure() {
    let _c = || assert!(1 == 2);
}

#[test]
fn r3_uncalled_block_closure() {
    let _c = || { assert!(1 == 2); };
}
";
    let diags = audit_rust_tests("crates/spawn-check/tests/r3_closure.rs", uncalled);
    assert_eq!(
        diags
            .iter()
            .filter(|d| d.kind == CheckKind::NoAssertions)
            .count(),
        2,
        "uncalled closures contribute zero checks: {diags:?}"
    );
    assert!(
        diags
            .iter()
            .all(|d| d.kind != CheckKind::TautologicalAssertion),
        "asserts inside uncalled closures are not live checks: {diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("r3_uncalled_expr_closure")),
        "NoAssertions must name the expression-closure test: {diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("r3_uncalled_block_closure")),
        "NoAssertions must name the block-closure test: {diags:?}"
    );

    // An immediately-invoked parenthesized closure DOES execute its body.
    let iife = r"
#[test]
fn r3_iife_closure_runs() {
    (|| { assert!(1 == 2); })();
}
";
    let diags = audit_rust_tests("crates/spawn-check/tests/r3_iife.rs", iife);
    assert!(
        diags.is_empty(),
        "IIFE closure body is a live check: {diags:?}"
    );
}

#[test]
fn r3_tautological_assertion_strict_determinism_table() {
    // P2-8: only bool literals / bool-not and identical deterministic literal
    // operands are hard tautologies.
    let positives: &[(&str, &str)] = &[
        ("assert!(true);", "assert!(true)"),
        ("assert!(false);", "assert!(false)"),
        ("assert!(!true);", "assert!(!true)"),
        ("assert!(!false);", "assert!(!false)"),
        ("assert_eq!(1, 1);", "assert_eq!(1 == 1)"),
        (
            "assert_eq!((42, \"a\"), (42, \"a\"));",
            "(42,\"a\") == (42,\"a\")",
        ),
        ("assert_eq!(-1, -1);", "- 1 == - 1"),
        ("assert_ne!(1, 1);", "assert_ne!(1 != 1)"),
    ];
    for (fragment, expected) in positives {
        let msgs = r3_taut_messages(fragment);
        assert_eq!(
            msgs.len(),
            1,
            "one tautology expected for {fragment}: {msgs:?}"
        );
        assert!(
            msgs[0].contains(expected),
            "fragment {fragment}: message {:?} missing {expected:?}",
            msgs[0]
        );
    }

    // Variables, negated variables, arithmetic, fields, calls, floats, and
    // variable self-comparisons are never provably deterministic tautologies.
    let negatives: &[&str] = &[
        "let x = 5; assert!(-x);",
        "let x = 5; assert_eq!(-x, -x);",
        "let a = 1; let b = 2; assert_eq!(a + b, a + b);",
        "let x = 5; assert_eq!(x, x);",
        "let s = S { x: 1 }; assert_eq!(s.x, s.x);",
        "assert_eq!(foo(), foo());",
        "assert_eq!(1.0, 1.0);",
        "let x = 7; assert!(x == x);",
    ];
    for fragment in negatives {
        let msgs = r3_taut_messages(fragment);
        assert!(
            msgs.is_empty(),
            "fragment {fragment} must not be a tautology: {msgs:?}"
        );
    }
}
