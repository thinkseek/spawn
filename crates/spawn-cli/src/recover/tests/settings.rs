#![cfg(test)]

use super::super::config::{Config, model_retries};
use super::super::credentials::resolve_credentials_path;

fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, value)| (*value).to_string())
    }
}

/// Issue #79's review (F5): the login an expired-login wait watches is
/// the engines' own, in the order `spawn loop` gives them a directory.
#[test]
fn the_credentials_are_the_engines_own_directorys() {
    let all = lookup(&[
        ("HOME", "/home/o"),
        ("CLAUDE_CONFIG_DIR", "/cc"),
        ("SPAWN_CLAUDE_CONFIG_DIR", "/data/fleet-claude/"),
    ]);
    assert_eq!(
        resolve_credentials_path(all).as_deref(),
        Some("/data/fleet-claude/.credentials.json")
    );
    let claude = lookup(&[
        ("HOME", "/home/o"),
        ("CLAUDE_CONFIG_DIR", "/cc"),
        ("SPAWN_CLAUDE_CONFIG_DIR", ""),
    ]);
    assert_eq!(
        resolve_credentials_path(claude).as_deref(),
        Some("/cc/.credentials.json")
    );
    let relative = lookup(&[("HOME", "/home/o"), ("SPAWN_CLAUDE_CONFIG_DIR", "fleet")]);
    assert_eq!(
        resolve_credentials_path(relative).as_deref(),
        Some("/home/o/.claude/.credentials.json")
    );
    let default_isolated = lookup(&[("HOME", "/home/o")]);
    assert_eq!(
        resolve_credentials_path(default_isolated).as_deref(),
        Some("/home/o/.local/state/spawn/claude-config/.credentials.json")
    );
    let inherited = lookup(&[
        ("HOME", "/home/o"),
        ("CLAUDE_CONFIG_DIR", "/cc"),
        ("SPAWN_CLAUDE_CONFIG_DIR", "inherit"),
    ]);
    assert_eq!(
        resolve_credentials_path(inherited).as_deref(),
        Some("/home/o/.claude/.credentials.json")
    );
    assert_eq!(resolve_credentials_path(lookup(&[])), None);
}

#[test]
fn the_settings_read_the_contracts_defaults_and_the_environment() {
    let defaults = Config::default();
    assert_eq!(defaults.resume_backoff, 10_000);
    assert_eq!(defaults.model_backoff, 60_000);
    assert_eq!(defaults.auth_retry, 1_800_000);
    assert_eq!(defaults.probe, 10_000);
    assert_eq!(defaults.model_retries, 3);
}

/// Objective 39: SPAWN_RECOVER_MODEL_RETRIES is a whole number from 1
/// to 20, 3 when unset; anything else is refused, naming the setting.
#[test]
fn the_model_retries_setting_is_a_whole_number_from_1_to_20() {
    assert_eq!(model_retries(None), Ok(3));
    assert_eq!(model_retries(Some("1")), Ok(1));
    assert_eq!(model_retries(Some("2")), Ok(2));
    assert_eq!(model_retries(Some(" 20 ")), Ok(20));
    for bad in ["0", "21", "-1", "two", "2.5", ""] {
        let refused = model_retries(Some(bad)).expect_err(bad);
        assert!(
            refused.contains("SPAWN_RECOVER_MODEL_RETRIES"),
            "{bad}: {refused}"
        );
    }
}
