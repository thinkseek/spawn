#![allow(missing_docs)]

use spawn_check::{
    CheckKind, LintAuditMode, Severity, audit_cargo_manifest, audit_commit_map_usage,
    audit_core_purity, audit_crate_lint_attrs, audit_crate_lint_attrs_allowing, audit_rust_lints,
    audit_rust_tests, file_inner_attr_signature, is_regular_diff_mode, module_directory,
    parse_ls_tree_modes, parse_raw_diff_z, resolve_mod_candidates, verify_pure_move,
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
    assert_eq!(
        kinds
            .iter()
            .filter(|&&k| k == CheckKind::TautologicalAssertion)
            .count(),
        3,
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

    // Pure identical operands remain tautological for both assert_ne and eq.
    let taut_ne = r"
        #[test]
        fn same_value_ne() {
            let x = 5;
            assert_ne!(x, x);
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", taut_ne);
    assert_eq!(
        diags
            .iter()
            .filter(|d| d.kind == CheckKind::TautologicalAssertion)
            .count(),
        1,
        "{diags:?}"
    );

    let taut_eq = r"
        #[test]
        fn same_value_eq() {
            let x = 5;
            assert_eq!(x, x);
        }
    ";
    let diags = audit_rust_tests("crates/spawn-check/tests/regression.rs", taut_eq);
    assert_eq!(
        diags
            .iter()
            .filter(|d| d.kind == CheckKind::TautologicalAssertion)
            .count(),
        1,
        "{diags:?}"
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
    // P1-4: rustc module roots for lib/main/bin/test/example/bench targets.
    assert_eq!(module_directory("src/lib.rs"), "src");
    assert_eq!(module_directory("src/main.rs"), "src");
    assert_eq!(module_directory("src/bin/tool.rs"), "src/bin");
    assert_eq!(module_directory("src/bin/tool/main.rs"), "src/bin/tool");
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
