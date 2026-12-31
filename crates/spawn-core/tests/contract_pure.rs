//! Black-box matrix for small pure contracts: path roles, named keys, message markers, and secret masks.

use spawn_core::command::NamedKey;
use spawn_core::id::CommandId;
use spawn_core::mask::{Mask, forms};
use spawn_core::message::{answer_line, marked, marker, markers};
use spawn_core::path_role::{PathRole, classify_path};

#[test]
fn path_role_classification_and_predicates() {
    use PathRole::*;
    let groups: &[(PathRole, &[&str])] = &[
        (
            ProductionSource {},
            &[
                "crates/spawn-core/src/lib.rs",
                "crates/spawn-core/src/redact.rs",
                "./crates/spawn-cli/src/main.rs",
                "crates/spawn-core/src/coord/chain.rs",
                "web/src/App.tsx",
                "scripts/disk.sh",
                "deploy/controller.sh",
                "scripts/scan.py",
                "Cargo.toml",
                "crates/spawn-core/Cargo.toml",
                "sql/schema.sql",
                "web/index.html",
                "././crates/spawn-core/src/lib.rs",
            ],
        ),
        (
            InCrateRustTest {},
            &[
                "crates/spawn-core/src/redact/tests.rs",
                "crates/spawn-core/src/task_recovery_tests.rs",
                "crates/spawn-cli/src/agent_jobs/tests.rs",
                "crates/spawn-core/src/bridge/tests/mod.rs",
                "crates/spawn-core/src/bridge/tests/trust_guard.rs",
                "crates/spawn-core/src/foo_test.rs",
                "crates/spawn-core/src/foo_tests.rs",
            ],
        ),
        (
            ExternalTestSuite {},
            &[
                "crates/spawn-core/tests/api.rs",
                "tests/foo.rs",
                "test/foo.sh",
                "__tests__/a.test.ts",
                "web/src/foo.spec.tsx",
                "benches/bench.rs",
                "examples/demo.rs",
                "testdata/fixture.json",
                "scripts/test-release-spawn.sh",
                "scripts/test_foo.py",
                "scripts/foo_test.go",
                "web/x/foo.test.js",
                "web/x/foo.spec.jsx",
                "tools/test_build.py",
            ],
        ),
        (
            RsiScenario {},
            &[
                "rsi/scenarios/017.sh",
                "rsi/scenarios/nightly/082.sh",
                "rsi/scenarios/retired-tests",
            ],
        ),
        (
            Documentation {},
            &[
                "tests/README.md",
                "docs/design.md",
                "README.markdown",
                "notes/change.txt",
                "guide.rst",
                "api.adoc",
            ],
        ),
        (
            BinaryAsset {},
            &[
                "tests/fixture.png",
                "web/public/logo.jpg",
                "assets/font.woff2",
                "assets/font.ttf",
                "assets/icon.pdf",
                "assets/anim.gif",
                "assets/photo.jpeg",
                "assets/icon.ico",
                "assets/anim.webp",
                "assets/font.eot",
                "assets/image.bmp",
                "games/ember-vault/assets/audio/sfx_crystal.wav",
                "assets/audio/bgm_boss.ogg",
                "assets/audio/hit.mp3",
                "assets/models/knight.glb",
                "assets/media/demo.mp4",
                "assets/runtime/game.wasm",
                "assets/textures/sky.ktx2",
            ],
        ),
    ];
    for (exp, paths) in groups {
        for path in *paths {
            assert_eq!(classify_path(path), *exp, "{path}");
        }
    }
}

#[test]
fn path_role_predicates() {
    use PathRole::*;
    assert!(InCrateRustTest {}.is_excluded_from_prod_dep_graph());
    assert!(ExternalTestSuite {}.is_excluded_from_prod_dep_graph());
    assert!(!ProductionSource {}.is_excluded_from_prod_dep_graph());
    assert!(!InCrateRustTest {}.is_exempt_from_adr013_scan());
    assert!(ExternalTestSuite {}.is_exempt_from_adr013_scan());
    assert!(RsiScenario {}.is_exempt_from_adr013_scan());
    assert!(!ProductionSource {}.is_exempt_from_adr013_scan());
    assert!(Documentation {}.is_documentation() && !BinaryAsset {}.is_documentation());
    assert!(BinaryAsset {}.is_binary_asset() && !Documentation {}.is_binary_asset());
}

#[test]
fn named_key_table_parse_and_json() {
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
    for (i, &(key, name, tmux)) in rows.iter().enumerate() {
        assert_eq!(
            (NamedKey::ALL[i], key.name(), key.tmux()),
            (key, name, tmux)
        );
        assert_eq!(NamedKey::from_name(name).unwrap(), key);
        if let Some(d) = name.strip_prefix("digit") {
            assert_eq!(NamedKey::from_name(d).unwrap(), key);
        }
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, format!("\"{name}\""));
        assert_eq!(serde_json::from_str::<NamedKey>(&json).unwrap(), key);
    }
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
    assert!(serde_json::from_str::<NamedKey>("\"bogus\"").is_err());
}

#[test]
fn message_markers_and_secret_mask() {
    assert_eq!(marker(CommandId(7)), "[spawn message #7]");
    let line = answer_line(CommandId(7));
    assert!(line.contains("spawn ack 7 done") && line.contains("declined"));
    assert!(answer_line(CommandId(42)).contains("spawn ack 42 done"));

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

    assert_eq!(
        markers("before [spawn message #1] middle [spawn message #2] after"),
        vec![CommandId(1), CommandId(2)]
    );
    assert_eq!(
        markers("[spawn message #5] and again [spawn message #5] and #9 [spawn message #9]"),
        vec![CommandId(5), CommandId(9)]
    );
    for empty in ["no markers here", "[spawn message #]", "[spawn message #12"] {
        assert!(markers(empty).is_empty());
    }
    assert_eq!(markers("[spawn message #0]"), vec![CommandId(0)]);

    let secret = b"hunter2";
    let fs = forms(secret);
    assert!(!fs.is_empty() && fs.iter().any(|f| f == secret));
    let mut unique: Vec<&Vec<u8>> = fs.iter().collect();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), fs.len());
    let out = Mask::new(&[("pw".into(), secret.to_vec())], "PW").text("pwd hunter2 and base64");
    assert!(out.contains("[PW:pw]") && !out.contains("hunter2"));

    let mask = Mask::new(
        &[
            ("pw".into(), b"hunter2".to_vec()),
            ("tok".into(), b"abc123".to_vec()),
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
