//! Black-box matrix for small pure contracts: path roles, named keys, message markers, and secret masks.

use spawn_core::command::NamedKey;
use spawn_core::id::CommandId;
use spawn_core::mask::{Mask, forms};
use spawn_core::message::{answer_line, marked, marker, markers};
use spawn_core::path_role::{PathRole, classify_path};

#[test]
fn path_role_classification_table() {
    use PathRole::*;
    let rows: &[(&str, PathRole)] = &[
        ("crates/spawn-core/src/lib.rs", ProductionSource {}),
        ("crates/spawn-core/src/redact.rs", ProductionSource {}),
        ("./crates/spawn-cli/src/main.rs", ProductionSource {}),
        (
            "crates/spawn-core/src/coord/dag/types.rs",
            ProductionSource {},
        ),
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
        ("rsi/scenarios/017.sh", RsiScenario {}),
        ("rsi/scenarios/nightly/082.sh", RsiScenario {}),
        ("rsi/scenarios/retired-tests", RsiScenario {}),
        ("tests/README.md", Documentation {}),
        ("docs/design.md", Documentation {}),
        ("README.markdown", Documentation {}),
        ("notes/change.txt", Documentation {}),
        ("guide.rst", Documentation {}),
        ("api.adoc", Documentation {}),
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
        ("web/src/App.tsx", ProductionSource {}),
        ("scripts/disk.sh", ProductionSource {}),
        ("deploy/controller.sh", ProductionSource {}),
        ("scripts/scan.py", ProductionSource {}),
        ("Cargo.toml", ProductionSource {}),
        ("crates/spawn-core/Cargo.toml", ProductionSource {}),
        ("sql/schema.sql", ProductionSource {}),
        ("web/index.html", ProductionSource {}),
        ("././crates/spawn-core/src/lib.rs", ProductionSource {}),
    ];
    let bad: Vec<String> = rows
        .iter()
        .filter_map(|(path, exp)| {
            let got = classify_path(path);
            (got != *exp).then(|| format!("{path}: got {got:?}, expected {exp:?}"))
        })
        .collect();
    assert!(bad.is_empty(), "path role mismatches:\n{}", bad.join("\n"));
}

#[test]
fn path_role_predicates_are_canonical() {
    assert!(PathRole::InCrateRustTest {}.is_excluded_from_prod_dep_graph());
    assert!(PathRole::ExternalTestSuite {}.is_excluded_from_prod_dep_graph());
    assert!(!PathRole::ProductionSource {}.is_excluded_from_prod_dep_graph());
    assert!(!PathRole::InCrateRustTest {}.is_exempt_from_adr013_scan());
    assert!(PathRole::ExternalTestSuite {}.is_exempt_from_adr013_scan());
    assert!(PathRole::RsiScenario {}.is_exempt_from_adr013_scan());
    assert!(!PathRole::ProductionSource {}.is_exempt_from_adr013_scan());
    assert!(
        PathRole::Documentation {}.is_documentation()
            && !PathRole::BinaryAsset {}.is_documentation()
    );
    assert!(
        PathRole::BinaryAsset {}.is_binary_asset() && !PathRole::Documentation {}.is_binary_asset()
    );
}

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
        assert_eq!(NamedKey::ALL[i], *key);
        assert_eq!(key.name(), *name);
        assert_eq!(key.tmux(), *tmux);
        assert_eq!(NamedKey::from_name(name).unwrap(), *key);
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
    for n in [0, 10, 255] {
        assert_eq!(NamedKey::digit(n), None);
    }
    for bad in [
        "", "digit0", "digit10", "space", "enter ", "ESC", "10", "123",
    ] {
        assert!(NamedKey::from_name(bad).is_err(), "{bad:?}");
    }
    assert!(NamedKey::from_name("nope").unwrap_err().contains("escape"));
}

#[test]
fn named_key_json_round_trips_through_name() {
    for key in NamedKey::ALL {
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, format!("\"{}\"", key.name()));
        assert_eq!(serde_json::from_str::<NamedKey>(&json).unwrap(), key);
    }
    assert!(serde_json::from_str::<NamedKey>("\"bogus\"").is_err());
}

#[test]
fn marker_and_answer_line_are_stable() {
    assert_eq!(marker(CommandId(7)), "[spawn message #7]");
    let line = answer_line(CommandId(7));
    assert!(line.contains("spawn ack 7 done") && line.contains("declined"));
    assert!(answer_line(CommandId(42)).contains("spawn ack 42 done"));
}

#[test]
fn marked_framing_one_line_vs_multiline() {
    let one = marked("hello", CommandId(1), true);
    assert!(
        one.contains("hello [spawn message #1]")
            && !one.contains("\n\n")
            && one.contains("spawn ack 1 done")
    );
    let multi = marked("line1\nline2", CommandId(2), false);
    assert!(
        multi.starts_with("line1\nline2\n\n[spawn message #2]\n")
            && multi.contains("spawn ack 2 done")
    );
    assert!(marked("a\nb", CommandId(3), true).contains("\n\n[spawn message #3]"));
}

#[test]
fn markers_extract_ids_in_order_and_deduplicate() {
    assert_eq!(
        markers("before [spawn message #1] middle [spawn message #2] after"),
        vec![CommandId(1), CommandId(2)]
    );
    assert_eq!(
        markers("[spawn message #5] and again [spawn message #5] and #9 [spawn message #9]"),
        vec![CommandId(5), CommandId(9)]
    );
    assert!(markers("no markers here").is_empty());
    assert!(markers("[spawn message #]").is_empty());
    assert!(markers("[spawn message #12").is_empty());
    assert_eq!(markers("[spawn message #0]"), vec![CommandId(0)]);
}

#[test]
fn mask_forms_include_raw_json_url_and_base64_shifts() {
    let secret = b"hunter2";
    let fs = forms(secret);
    assert!(!fs.is_empty() && fs.iter().any(|f| f == secret));
    let mut unique: Vec<&Vec<u8>> = fs.iter().collect();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), fs.len());
    let out =
        Mask::new(&[("pw".to_string(), secret.to_vec())], "PW").text("pwd hunter2 and base64");
    assert!(out.contains("[PW:pw]") && !out.contains("hunter2"));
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
    assert!(
        out.contains("[S:pw]")
            && out.contains("[S:tok]")
            && !out.contains("hunter2")
            && !out.contains("abc123")
    );
    assert!(String::from_utf8_lossy(&mask.bytes(b"hunter2")).contains("[S:pw]"));
    assert_eq!(mask.text("nothing here"), "nothing here");
}
