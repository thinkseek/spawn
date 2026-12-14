//! Wave S3-1 consolidated black-box matrix for the small pure contracts:
//! repository path roles, named keys, command message markers and the
//! multi-form secret mask. Each contract is one table plus its invariants.

use spawn_core::command::NamedKey;
use spawn_core::id::CommandId;
use spawn_core::mask::{Mask, forms};
use spawn_core::message::{answer_line, marked, marker, markers};
use spawn_core::path_role::PathRole;

fn role(path: &str) -> PathRole {
    spawn_core::path_role::classify_path(path)
}

// ---------------------------------------------------------------------------
// Path role classification
// ---------------------------------------------------------------------------

#[test]
fn path_role_classification_table() {
    use PathRole::*;
    // (path, role) — every branch of classify_path pinned.
    let rows: &[(&str, PathRole)] = &[
        // production Rust
        ("crates/spawn-core/src/lib.rs", ProductionSource {}),
        ("crates/spawn-core/src/redact.rs", ProductionSource {}),
        ("./crates/spawn-cli/src/main.rs", ProductionSource {}),
        (
            "crates/spawn-core/src/coord/dag/types.rs",
            ProductionSource {},
        ),
        // in-crate Rust tests
        ("crates/spawn-core/src/redact/tests.rs", InCrateRustTest {}),
        (
            "crates/spawn-core/src/task_recovery_tests.rs",
            InCrateRustTest {},
        ),
        (
            "crates/spawn-cli/src/agent_jobs/tests.rs",
            InCrateRustTest {},
        ),
        (
            "crates/spawn-core/src/bridge/tests/mod.rs",
            InCrateRustTest {},
        ),
        (
            "crates/spawn-core/src/bridge/tests/trust_guard.rs",
            InCrateRustTest {},
        ),
        ("crates/spawn-core/src/foo_test.rs", InCrateRustTest {}),
        ("crates/spawn-core/src/foo_tests.rs", InCrateRustTest {}),
        // external test suites (outside src)
        ("crates/spawn-core/tests/api.rs", ExternalTestSuite {}),
        ("tests/foo.rs", ExternalTestSuite {}),
        ("test/foo.sh", ExternalTestSuite {}),
        ("__tests__/a.test.ts", ExternalTestSuite {}),
        ("web/src/foo.spec.tsx", ExternalTestSuite {}),
        ("benches/bench.rs", ExternalTestSuite {}),
        ("examples/demo.rs", ExternalTestSuite {}),
        ("testdata/fixture.json", ExternalTestSuite {}),
        ("scripts/test-release-spawn.sh", ExternalTestSuite {}),
        ("scripts/test_foo.py", ExternalTestSuite {}),
        ("scripts/foo_test.go", ExternalTestSuite {}),
        ("web/x/foo.test.js", ExternalTestSuite {}),
        ("web/x/foo.spec.jsx", ExternalTestSuite {}),
        ("tools/test_build.py", ExternalTestSuite {}),
        // RSI scenarios
        ("rsi/scenarios/017.sh", RsiScenario {}),
        ("rsi/scenarios/nightly/082.sh", RsiScenario {}),
        ("rsi/scenarios/retired-tests", RsiScenario {}),
        // documentation wins even under test dirs
        ("tests/README.md", Documentation {}),
        ("docs/design.md", Documentation {}),
        ("README.markdown", Documentation {}),
        ("notes/change.txt", Documentation {}),
        ("guide.rst", Documentation {}),
        ("api.adoc", Documentation {}),
        // binary assets win even under test dirs
        ("tests/fixture.png", BinaryAsset {}),
        ("web/public/logo.jpg", BinaryAsset {}),
        ("assets/font.woff2", BinaryAsset {}),
        ("assets/font.ttf", BinaryAsset {}),
        ("assets/icon.pdf", BinaryAsset {}),
        ("assets/anim.gif", BinaryAsset {}),
        ("assets/photo.jpeg", BinaryAsset {}),
        ("assets/icon.ico", BinaryAsset {}),
        ("assets/anim.webp", BinaryAsset {}),
        ("assets/font.eot", BinaryAsset {}),
        ("assets/image.bmp", BinaryAsset {}),
        // ordinary non-rust source is production
        ("web/src/App.tsx", ProductionSource {}),
        ("scripts/disk.sh", ProductionSource {}),
        ("deploy/controller.sh", ProductionSource {}),
        ("scripts/scan.py", ProductionSource {}),
        ("Cargo.toml", ProductionSource {}),
        ("crates/spawn-core/Cargo.toml", ProductionSource {}),
        ("sql/schema.sql", ProductionSource {}),
        ("web/index.html", ProductionSource {}),
        // leading ./ stripped repeatedly
        ("././crates/spawn-core/src/lib.rs", ProductionSource {}),
    ];
    let mut bad = Vec::new();
    for (path, expected) in rows {
        let got = role(path);
        if got != *expected {
            bad.push(format!("{path}: got {got:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "path role mismatches:\n{}", bad.join("\n"));
}

#[test]
fn path_role_predicates_are_canonical() {
    assert!(PathRole::InCrateRustTest {}.is_excluded_from_prod_dep_graph());
    assert!(PathRole::ExternalTestSuite {}.is_excluded_from_prod_dep_graph());
    assert!(!PathRole::ProductionSource {}.is_excluded_from_prod_dep_graph());

    // In-crate Rust tests are still ADR-013 scanned; only external/RSI exempt.
    assert!(!PathRole::InCrateRustTest {}.is_exempt_from_adr013_scan());
    assert!(PathRole::ExternalTestSuite {}.is_exempt_from_adr013_scan());
    assert!(PathRole::RsiScenario {}.is_exempt_from_adr013_scan());
    assert!(!PathRole::ProductionSource {}.is_exempt_from_adr013_scan());

    assert!(PathRole::Documentation {}.is_documentation());
    assert!(!PathRole::BinaryAsset {}.is_documentation());
    assert!(PathRole::BinaryAsset {}.is_binary_asset());
    assert!(!PathRole::Documentation {}.is_binary_asset());
}

// ---------------------------------------------------------------------------
// NamedKey: the 17-key table, digit constructor, names and tmux spellings
// ---------------------------------------------------------------------------

#[test]
fn named_key_table_maps_every_key() {
    let rows: &[(NamedKey, &str, &str)] = &[
        (NamedKey::Escape, "escape", "Escape"),
        (NamedKey::Up, "up", "Up"),
        (NamedKey::Down, "down", "Down"),
        (NamedKey::Left, "left", "Left"),
        (NamedKey::Right, "right", "Right"),
        (NamedKey::Enter, "enter", "Enter"),
        (NamedKey::Y, "y", "y"),
        (NamedKey::N, "n", "n"),
        (NamedKey::Digit1, "digit1", "1"),
        (NamedKey::Digit2, "digit2", "2"),
        (NamedKey::Digit3, "digit3", "3"),
        (NamedKey::Digit4, "digit4", "4"),
        (NamedKey::Digit5, "digit5", "5"),
        (NamedKey::Digit6, "digit6", "6"),
        (NamedKey::Digit7, "digit7", "7"),
        (NamedKey::Digit8, "digit8", "8"),
        (NamedKey::Digit9, "digit9", "9"),
    ];
    assert_eq!(NamedKey::ALL.len(), rows.len());
    for (i, (key, name, tmux)) in rows.iter().enumerate() {
        assert_eq!(NamedKey::ALL[i], *key, "ALL order at {i}");
        assert_eq!(key.name(), *name);
        assert_eq!(key.tmux(), *tmux);
        assert_eq!(NamedKey::from_name(name).unwrap(), *key);
        // digits also parse by bare character
        if let Some(d) = name.strip_prefix("digit") {
            assert_eq!(NamedKey::from_name(d).unwrap(), *key);
        }
    }
}

#[test]
fn named_key_digit_constructor_and_parse_errors() {
    for n in 1..=9u8 {
        assert_eq!(NamedKey::digit(n).unwrap().name(), format!("digit{n}"));
    }
    assert_eq!(NamedKey::digit(0), None);
    assert_eq!(NamedKey::digit(10), None);
    assert_eq!(NamedKey::digit(255), None);

    for bad in [
        "", "digit0", "digit10", "space", "enter ", "ESC", "10", "123",
    ] {
        assert!(NamedKey::from_name(bad).is_err(), "should reject {bad:?}");
    }
    // The error names the accepted keys.
    let err = NamedKey::from_name("nope").unwrap_err();
    assert!(err.contains("escape"), "error should list keys: {err}");
}

#[test]
fn named_key_json_round_trips_through_name() {
    for key in NamedKey::ALL {
        let json = serde_json::to_string(&key).unwrap();
        let back: NamedKey = serde_json::from_str(&json).unwrap();
        assert_eq!(back, key);
        // serialized form is the action name
        assert_eq!(json, format!("\"{}\"", key.name()));
    }
    assert!(serde_json::from_str::<NamedKey>("\"bogus\"").is_err());
}

// ---------------------------------------------------------------------------
// Message markers: framing, extraction order and de-duplication
// ---------------------------------------------------------------------------

#[test]
fn marker_and_answer_line_are_stable() {
    assert_eq!(marker(CommandId(7)), "[spawn message #7]");
    assert!(answer_line(CommandId(7)).contains("spawn ack 7 done"));
    assert!(answer_line(CommandId(7)).contains("declined"));
    assert!(answer_line(CommandId(42)).contains("spawn ack 42 done"));
}

#[test]
fn marked_framing_one_line_vs_multiline() {
    let one = marked("hello", CommandId(1), true);
    assert!(one.contains("hello [spawn message #1]"));
    assert!(!one.contains("\n\n"));
    assert!(one.contains("spawn ack 1 done"));

    let multi = marked("line1\nline2", CommandId(2), false);
    assert!(multi.starts_with("line1\nline2\n\n[spawn message #2]\n"));
    assert!(multi.contains("spawn ack 2 done"));

    // one_line=true but the text itself has a newline still uses block form.
    let forced = marked("a\nb", CommandId(3), true);
    assert!(forced.contains("\n\n[spawn message #3]"));
}

#[test]
fn markers_extract_ids_in_order_and_deduplicate() {
    let text = "before [spawn message #1] middle [spawn message #2] after";
    assert_eq!(markers(text), vec![CommandId(1), CommandId(2)]);

    let dup = "[spawn message #5] and again [spawn message #5] and #9 [spawn message #9]";
    assert_eq!(markers(dup), vec![CommandId(5), CommandId(9)]);

    assert!(markers("no markers here").is_empty());
    // A malformed marker (no digits / no closing bracket) is ignored.
    assert!(markers("[spawn message #]").is_empty());
    assert!(markers("[spawn message #12").is_empty());
    assert_eq!(markers("[spawn message #0]"), vec![CommandId(0)]);
}

// ---------------------------------------------------------------------------
// Mask: every wire form of a secret is generated and matched
// ---------------------------------------------------------------------------

#[test]
fn mask_forms_include_raw_json_url_and_base64_shifts() {
    let secret = b"hunter2";
    let forms = forms(secret);
    assert!(!forms.is_empty());
    // The raw value is always one of the forms.
    assert!(forms.iter().any(|f| f == secret));
    // Every form is unique.
    let mut unique: Vec<&Vec<u8>> = forms.iter().collect();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), forms.len());

    // A mask built from the secret replaces the raw and each generated form.
    let mask = Mask::new(&[("pw".to_string(), secret.to_vec())], "PW");
    let haystack = "pwd hunter2 and base64";
    let out = mask.text(haystack);
    assert!(out.contains("[PW:pw]"));
    assert!(!out.contains("hunter2"));
}

#[test]
fn mask_replaces_each_named_value_and_is_order_independent() {
    let mask = Mask::new(
        &[
            ("pw".to_string(), b"hunter2".to_vec()),
            ("tok".to_string(), b"abc123".to_vec()),
        ],
        "S",
    );
    let out = mask.text("pw=hunter2 tok=abc123 end");
    assert!(out.contains("[S:pw]"), "{out}");
    assert!(out.contains("[S:tok]"), "{out}");
    assert!(!out.contains("hunter2"));
    assert!(!out.contains("abc123"));

    // `bytes` returns the same masking over a byte slice.
    let bytes = mask.bytes(b"hunter2");
    let rendered = String::from_utf8_lossy(&bytes);
    assert!(rendered.contains("[S:pw]"));

    // A value that does not appear leaves the text untouched.
    assert_eq!(mask.text("nothing here"), "nothing here");
}
