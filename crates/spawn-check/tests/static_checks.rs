#![allow(missing_docs)]

use spawn_check::{
    CheckKind, Severity, audit_cargo_manifest, audit_commit_map_usage, audit_core_purity,
    audit_crate_lint_attrs, audit_crate_lint_attrs_allowing, audit_rust_tests,
    file_inner_attr_signature, is_regular_diff_mode, module_directory, parse_raw_diff_z,
    resolve_mod_candidates, verify_pure_move,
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
            let v = vec![x, x + 1,];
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
            let v = vec![x, x + 1];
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
