//! The loop's reload transaction over a real file: swapped whole, failed or
//! refused with the settings in force kept whole, and never a value in what
//! it says.

use std::path::PathBuf;

use spawn_core::bridge::ModelRelay;

use super::{Disk, Relay, Reloader, Settings};
use crate::config_reload::Outcome;
use crate::dispatch::Bounds;

const OLD_URL: &str = "postgres://spawn:old-secret@127.0.0.1/spawn";

/// This process's environment as the test has it: the start's values.
fn environment(name: &str) -> Option<String> {
    match name {
        "SPAWN_DATABASE_URL" => Some(OLD_URL.to_string()),
        "SPAWN_WORKER" => Some("loop-1".to_string()),
        "SPAWN_ALERT_DISK_LOW_GB" => Some("40".to_string()),
        "SPAWN_ALERT_DISK_OK_GB" => Some("45".to_string()),
        "SPAWN_MODEL_RELAY" => Some("http://127.0.0.1:8791".to_string()),
        _ => None,
    }
}

/// The settings in force at start over [`environment`].
fn boot() -> Settings {
    Settings::boot(
        Bounds::default(),
        Disk {
            low_gb: 40,
            ok_gb: 45,
        },
        &environment,
    )
}

/// A reloader at start over [`environment`], whose reload file holds
/// `text`, and the scratch directory.
fn reloader_over(text: &str) -> (Reloader, PathBuf) {
    let dir = crate::storage::tests::scratch("loop-reload");
    let file = dir.join("spawn.env");
    std::fs::write(&file, text).expect("the reload file");
    (Reloader::new(Some(file), &environment, boot()), dir)
}

#[test]
fn a_valid_reload_swaps_the_settings_whole_and_names_the_keys_only() {
    let (mut reloader, dir) = reloader_over(&format!(
        "# the unit's file\nSPAWN_DATABASE_URL={OLD_URL}\nSPAWN_STALL_GATE_SECS=120\n\
         SPAWN_ALERT_DISK_LOW_GB=50\nSPAWN_ALERT_DISK_OK_GB = '60'\n\
         SPAWN_CHEAP_MODEL=deepseek-pro-secret-name\n"
    ));
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec![
                "SPAWN_STALL_GATE_SECS",
                "SPAWN_ALERT_DISK_LOW_GB",
                "SPAWN_ALERT_DISK_OK_GB",
                "SPAWN_CHEAP_MODEL",
            ]
        }
    );
    let line = outcome.line();
    assert!(
        line.starts_with("config.reloaded generation=1 keys=SPAWN_STALL_GATE_SECS,")
            && !line.contains("secret")
            && !line.contains("120")
            && !line.contains("deepseek"),
        "key names only, never a value: {line}"
    );
    let settings = reloader.settings();
    assert_eq!(settings.bounds.gate, 120_000);
    assert_eq!(settings.bounds.delivery, Bounds::default().delivery);
    assert_eq!(
        settings.disk,
        Disk {
            low_gb: 50,
            ok_gb: 60
        }
    );
    let Relay::Reloaded(Some(relay)) = &settings.relay else {
        panic!("a changed relay is the reload's: {:?}", settings.relay);
    };
    assert_eq!(relay.cheap_model, "deepseek-pro-secret-name");
    assert_eq!(relay.url, "http://127.0.0.1:8791");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_reload_that_changes_nothing_keeps_the_boot_relay_and_names_no_key() {
    let (mut reloader, dir) = reloader_over("SPAWN_ALERT_DISK_OK_GB=45\n");
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: Vec::new()
        }
    );
    assert_eq!(outcome.line(), "config.reloaded generation=1 keys=none");
    assert!(
        matches!(reloader.settings().relay, Relay::Boot(Some(_))),
        "an unchanged relay stays the runtime's own, preflight and all"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_margin_under_its_threshold_fails_the_reload_and_keeps_the_settings_whole() {
    let (mut reloader, dir) = reloader_over(
        "SPAWN_STALL_GATE_SECS=120\nSPAWN_ALERT_DISK_LOW_GB=70\nSPAWN_ALERT_DISK_OK_GB=60\n",
    );
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Failed {
            reason: "SPAWN_ALERT_DISK_OK_GB must be at least SPAWN_ALERT_DISK_LOW_GB".to_string()
        }
    );
    assert!(
        outcome
            .line()
            .starts_with("config.reload_failed: SPAWN_ALERT_DISK_OK_GB must be at least")
    );
    assert_eq!(
        reloader.settings(),
        &boot(),
        "nothing swapped, the bounds neither"
    );
    assert_eq!(reloader.generation, 0);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_value_that_does_not_parse_fails_the_reload_naming_the_key_never_the_value() {
    for (text, key) in [
        (
            "SPAWN_STALL_REVIEW_SECS=soon-secret\n",
            "SPAWN_STALL_REVIEW_SECS",
        ),
        (
            "SPAWN_ALERT_DISK_LOW_GB=-4-secret\n",
            "SPAWN_ALERT_DISK_LOW_GB",
        ),
    ] {
        let (mut reloader, dir) = reloader_over(text);
        let outcome = reloader.reload(&environment);
        let line = outcome.line();
        assert!(
            matches!(&outcome, Outcome::Failed { reason } if reason.starts_with(key)),
            "{line}"
        );
        assert!(!line.contains("secret"), "never a value: {line}");
        assert_eq!(reloader.settings(), &boot());
        std::fs::remove_dir_all(dir).ok();
    }
}

#[test]
fn a_reload_that_changes_a_setting_taken_at_start_is_refused_whole() {
    let (mut reloader, dir) = reloader_over(
        "SPAWN_DATABASE_URL=postgres://spawn:new-secret@127.0.0.1/spawn\n\
         SPAWN_WORKER=loop-2\nSPAWN_ENGINES=claude,agy\nSPAWN_STALL_GATE_SECS=120\n",
    );
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: vec!["SPAWN_DATABASE_URL", "SPAWN_ENGINES", "SPAWN_WORKER"]
        }
    );
    let line = outcome.line();
    assert!(
        line.starts_with(
            "config.reload_refused keys=SPAWN_DATABASE_URL,SPAWN_ENGINES,SPAWN_WORKER "
        ) && !line.contains("secret")
            && !line.contains("postgres"),
        "key names only, never a value: {line}"
    );
    assert_eq!(reloader.settings(), &boot(), "the stall bound neither");
    assert_eq!(reloader.generation, 0);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn no_file_or_an_unreadable_line_fails_the_reload_and_names_no_path() {
    let mut reloader = Reloader::new(None, &environment, boot());
    assert!(matches!(
        reloader.reload(&environment),
        Outcome::Failed { reason } if reason.starts_with("SPAWN_RELOAD_FILE is not set")
    ));
    let (mut reloader, dir) = reloader_over("export SPAWN_STALL_GATE_SECS=120\n");
    let outcome = reloader.reload(&environment);
    let line = outcome.line();
    assert!(
        matches!(&outcome, Outcome::Failed { reason } if reason.starts_with("SPAWN_RELOAD_FILE line 1: ")),
        "{line}"
    );
    assert!(
        !line.contains(&dir.display().to_string()),
        "no path: {line}"
    );
    assert_eq!(reloader.settings(), &boot());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn turning_the_relay_off_names_its_switch_alone_and_reloads_to_none() {
    let (mut reloader, dir) = reloader_over("SPAWN_MODEL_RELAY=off\n");
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec!["SPAWN_MODEL_RELAY"]
        }
    );
    assert_eq!(reloader.settings().relay, Relay::Reloaded(None));
    let off: Option<ModelRelay> = None;
    assert_eq!(
        super::relay_changed(off.as_ref(), off.as_ref()),
        Vec::<&str>::new()
    );
    std::fs::remove_dir_all(dir).ok();
}
