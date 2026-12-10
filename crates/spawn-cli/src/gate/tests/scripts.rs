#![cfg(test)]

use super::super::missing_script;
use super::PrivateDirectory;
use spawn_core::coord::{Acceptance, Text};

/// A contract's acceptance needs the gate script that gives its evidence:
/// `<name>.sh` for a scenario, `check-<name>.sh` (or `<name>.sh`) for a
/// check, `check-tests.sh` for a test, none for a review; none is missing
/// where no gate directory is.
#[test]
fn a_missing_gate_script_is_named_by_its_canonical_file() {
    let gate = PrivateDirectory::create().expect("gate");
    let text = |name: &str| Text::new(name).expect("text");
    let scenario = Acceptance::Scenario { name: text("103") };
    let check = Acceptance::Check {
        name: text("clippy"),
    };
    let named_test = Acceptance::Test {
        name: text("test_a::A::test_one"),
    };
    let missing = |acceptance: &Acceptance| missing_script(gate.path(), acceptance);
    assert_eq!(missing(&scenario).as_deref(), Some("103.sh"));
    assert_eq!(missing(&check).as_deref(), Some("check-clippy.sh"));
    assert_eq!(missing(&named_test).as_deref(), Some("check-tests.sh"));
    assert_eq!(missing(&Acceptance::Review {}), None);
    for script in ["103.sh", "clippy.sh", "check-tests.sh"] {
        std::fs::write(gate.path().join(script), "#!/bin/sh\n").expect("script");
    }
    assert_eq!(missing(&scenario), None);
    assert_eq!(
        missing(&check),
        None,
        "a check's bare <name>.sh gives it too"
    );
    assert_eq!(missing(&named_test), None);
    let named = Acceptance::Check {
        name: text("check-features.sh"),
    };
    assert_eq!(missing(&named).as_deref(), Some("check-features.sh"));
    let nowhere = std::path::Path::new("/nonexistent/spawn-gate");
    assert_eq!(missing_script(nowhere, &scenario), None);
}

/// The generic Python `check-tests.sh` template keeps its contract
/// (scripts/rsi/test-check-tests-python.sh): an empty `tests/` passes, a
/// passing test prints its `VERIFIED_TESTS` token, a failing one fails, and
/// a base test deleted or renamed under `SPAWN_BASELINE_TREE` fails.
#[test]
fn the_python_check_tests_template_keeps_its_baseline_tests() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = PrivateDirectory::create().expect("tmp");
    let out = std::process::Command::new("sh")
        .arg(root.join("scripts/rsi/test-check-tests-python.sh"))
        .env("TMPDIR", tmp.path())
        .output()
        .expect("run the template's tests");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("test-check-tests-python: ok"), "{text}");
}
