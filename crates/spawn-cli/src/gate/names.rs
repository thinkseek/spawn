//! Script file names: a check's (`check-<name>.sh`), a scenario's
//! (`<name>.sh`), and the lists of them a verdict or a fact carries.

use std::path::Path;

/// Whether `name` is a check's file name, `check-<name>.sh` with no path.
pub(crate) fn is_check_name(name: &str) -> bool {
    name.strip_prefix("check-")
        .and_then(|rest| rest.strip_suffix(".sh"))
        .is_some_and(|stem| !stem.is_empty())
        && name.len() <= 100
        && !name.contains('/')
}

/// The verdict's `flakes`: the names of checks (`check-<name>.sh`, no path)
/// that failed once and passed again; anything else in the list is dropped.
pub(super) fn flakes(value: &serde_json::Value) -> Vec<String> {
    value
        .get("flakes")
        .and_then(serde_json::Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|name| is_check_name(name))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A fact's list `key` of script file names (a scenario's or a check's,
/// `<name>.sh` with no path), in order; anything else in it is dropped.
pub(super) fn script_names(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|name| is_scenario_name(name) || is_check_name(name))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The verdict's `main_red_scenarios`: scenario file names only (a name
/// `<name>.sh` with no path that is not a check's), in order.
pub(super) fn main_red_scenarios(value: &serde_json::Value) -> Vec<String> {
    value
        .get("main_red_scenarios")
        .and_then(serde_json::Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|name| is_scenario_name(name))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `name` is a scenario's file name, `<name>.sh` with no path, and
/// not a check's.
pub(super) fn is_scenario_name(name: &str) -> bool {
    name.strip_suffix(".sh").is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }) && name.len() <= 100
        && !is_check_name(name)
}

/// The scenario file names (`*.sh`) in the controller's checkout, sorted;
/// none in a directory that does not exist. Their number is the count the
/// scenario floor holds.
pub(crate) fn scenario_names(directory: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("read {}: {error}", directory.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("read {}: {error}", directory.display()))?
            .path();
        if path.extension().and_then(|text| text.to_str()) == Some("sh")
            && let Some(name) = path.file_name()
        {
            names.push(name.to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// The gate script `acceptance` needs that the gate directory `gate` does
/// not hold (its canonical name): a contract whose evidence no script of
/// its gate can give. None when one is held, when a review needs none, or
/// when `gate` is no directory (no gate judges there at all).
pub(crate) fn missing_script(
    gate: &Path,
    acceptance: &spawn_core::coord::Acceptance,
) -> Option<String> {
    let scripts = acceptance.gate_scripts();
    if !gate.is_dir() || scripts.iter().any(|script| gate.join(script).is_file()) {
        return None;
    }
    scripts.into_iter().next()
}

fn is_valid_test_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 240
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'))
}

/// Passing named Rust unit/integration tests reported primarily via unprefixed
/// stdout `VERIFIED_TESTS <t1> <t2> ...` lines emitted by
/// `scripts/rsi/gate.sh::verdict()` (keeping `$SPAWN_GATE_VERDICT` strictly
/// under `spawn-node`'s 64 KiB `MaxVerdict` cap), while JSON `verified_tests`
/// remains accepted for compatibility.
pub(super) fn verified_tests_of(value: &serde_json::Value, output: &str) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut tests = Vec::new();
    let mut push = |raw: &str| {
        let token = raw.trim();
        if is_valid_test_token(token) && seen.insert(token.to_string()) {
            tests.push(token.to_string());
        }
    };
    if let Some(array) = value
        .get("verified_tests")
        .and_then(serde_json::Value::as_array)
    {
        for item in array {
            if let Some(raw) = item.as_str() {
                push(raw);
            }
        }
        return tests;
    }
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("VERIFIED_TESTS ") {
            for token in rest.split_whitespace() {
                push(token);
            }
        }
    }
    tests
}
