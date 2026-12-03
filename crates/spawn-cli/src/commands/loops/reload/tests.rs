//! The loop's reload transaction over a real file: swapped whole, failed or
//! refused with the settings in force kept whole, and never a value in what
//! it says.

use std::path::PathBuf;

use spawn_core::bridge::ModelRelay;

use super::{Check, Disk, Relay, Reloader, Settings};
use crate::config_reload::{Lookup, Outcome};
use crate::dispatch::Bounds;
use crate::runtime::RelaySource;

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

/// A relay check that answers: the relay as read.
const ANSWERS: Check<'static> =
    &|relay: Option<ModelRelay>, _: Lookup<'_>| -> Result<Option<ModelRelay>, String> { Ok(relay) };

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

/// A reloader at start over [`environment`] and a reload file holding
/// `at_start`, whose file then holds `text`, and the scratch directory.
fn reloader_from(at_start: &str, text: &str) -> (Reloader, PathBuf) {
    let dir = crate::storage::tests::scratch("loop-reload");
    let file = dir.join("spawn.env");
    std::fs::write(&file, at_start).expect("the reload file at start");
    let reloader = Reloader::new(Some(file.clone()), boot());
    std::fs::write(&file, text).expect("the reload file");
    (reloader, dir)
}

/// [`reloader_from`] a file empty at start: what is in force is the
/// process's environment alone.
fn reloader_over(text: &str) -> (Reloader, PathBuf) {
    reloader_from("", text)
}

#[test]
fn a_valid_reload_swaps_the_settings_whole_and_names_the_keys_only() {
    let (mut reloader, dir) = reloader_over(&format!(
        "# the unit's file\nSPAWN_DATABASE_URL={OLD_URL}\nSPAWN_STALL_GATE_SECS=120\n\
         SPAWN_ALERT_DISK_LOW_GB=50\nSPAWN_ALERT_DISK_OK_GB = '60'\n\
         SPAWN_CHEAP_MODEL=deepseek-pro-secret-name\n"
    ));
    let outcome = reloader.reload(&environment, ANSWERS);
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
    let Relay::Reloaded {
        read: Some(relay), ..
    } = &settings.relay
    else {
        panic!("a changed relay is the reload's: {:?}", settings.relay);
    };
    assert_eq!(relay.cheap_model, "deepseek-pro-secret-name");
    assert_eq!(relay.url, "http://127.0.0.1:8791");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_reload_that_changes_nothing_keeps_the_boot_relay_and_names_no_key() {
    let (mut reloader, dir) = reloader_over("SPAWN_ALERT_DISK_OK_GB=45\n");
    let outcome = reloader.reload(&environment, ANSWERS);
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
    let outcome = reloader.reload(&environment, ANSWERS);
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
        let outcome = reloader.reload(&environment, ANSWERS);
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
    let outcome = reloader.reload(&environment, ANSWERS);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: ["SPAWN_DATABASE_URL", "SPAWN_ENGINES", "SPAWN_WORKER"]
                .map(String::from)
                .to_vec()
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
    let mut reloader = Reloader::new(None, boot());
    assert!(matches!(
        reloader.reload(&environment, ANSWERS),
        Outcome::Failed { reason } if reason.starts_with("SPAWN_RELOAD_FILE is not set")
    ));
    let (mut reloader, dir) = reloader_over("export SPAWN_STALL_GATE_SECS=120\n");
    let outcome = reloader.reload(&environment, ANSWERS);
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
    let outcome = reloader.reload(&environment, ANSWERS);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec!["SPAWN_MODEL_RELAY"]
        }
    );
    assert_eq!(
        reloader.settings().relay,
        Relay::Reloaded {
            read: None,
            checked: None
        }
    );
    let off: Option<ModelRelay> = None;
    assert_eq!(
        super::relay_changed(off.as_ref(), off.as_ref()),
        Vec::<&str>::new()
    );
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_setting_outside_the_reloadable_ones_refuses_the_reload_whatever_it_is() {
    let (mut reloader, dir) = reloader_over(
        "SPAWN_STALL_GATE_SECS=120\nSPAWN_LOOP_INTERVAL_MS=250\nSPAWN_MODEL_PREFLIGHT=strict\n\
         SPAWN_WORKER=loop-1\n",
    );
    let outcome = reloader.reload(&environment, ANSWERS);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: ["SPAWN_LOOP_INTERVAL_MS", "SPAWN_MODEL_PREFLIGHT"]
                .map(String::from)
                .to_vec()
        },
        "named whatever they are; an unchanged one (SPAWN_WORKER) is not"
    );
    assert_eq!(reloader.settings(), &boot(), "the stall bound neither");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_malformed_relay_fails_the_reload_before_it_is_checked_and_keeps_the_old_one() {
    for url in [
        "127.0.0.1:8791",
        "ftp://relay:8791",
        "http://user:pw-secret@relay:8791",
        "http://",
    ] {
        let (mut reloader, dir) = reloader_over(&format!(
            "SPAWN_MODEL_RELAY={url}\nSPAWN_STALL_GATE_SECS=120\n"
        ));
        let never = |_: Option<ModelRelay>, _: Lookup<'_>| -> Result<Option<ModelRelay>, String> {
            panic!("a malformed relay is never probed")
        };
        let outcome = reloader.reload(&environment, &never);
        let line = outcome.line();
        assert!(
            matches!(&outcome, Outcome::Failed { reason } if reason.starts_with("SPAWN_MODEL_RELAY must be")),
            "{line}"
        );
        assert!(
            !line.contains("secret") && !line.contains("8791"),
            "never a value: {line}"
        );
        assert_eq!(reloader.settings(), &boot(), "the old relay stays");
        std::fs::remove_dir_all(dir).ok();
    }
}

#[test]
fn a_changed_relay_is_checked_and_a_refusal_fails_the_reload_whole() {
    let (mut reloader, dir) =
        reloader_over("SPAWN_MODEL_RELAY=http://127.0.0.1:9999\nSPAWN_STALL_GATE_SECS=120\n");
    let strict = |_: Option<ModelRelay>, _: Lookup<'_>| -> Result<Option<ModelRelay>, String> {
        Err("model endpoint preflight failed (SPAWN_MODEL_PREFLIGHT=strict)".to_string())
    };
    let outcome = reloader.reload(&environment, &strict);
    assert!(
        matches!(&outcome, Outcome::Failed { reason } if reason.contains("SPAWN_MODEL_PREFLIGHT=strict")),
        "{outcome:?}"
    );
    assert_eq!(reloader.settings(), &boot());
    // Under `warn` a relay that does not answer is cleared for launches,
    // and a runtime built later checks the relay the file read, not the
    // start's.
    let warn =
        |_: Option<ModelRelay>, _: Lookup<'_>| -> Result<Option<ModelRelay>, String> { Ok(None) };
    let outcome = reloader.reload(&environment, &warn);
    assert!(matches!(outcome, Outcome::Reloaded { .. }), "{outcome:?}");
    let relay = &reloader.settings().relay;
    let Relay::Reloaded {
        read: Some(read),
        checked: None,
    } = relay
    else {
        panic!("the read relay kept, launches behind none: {relay:?}");
    };
    assert_eq!(read.url, "http://127.0.0.1:9999");
    assert_eq!(relay.source(), RelaySource::Reloaded(Some(read.clone())));
    assert_eq!(Relay::Boot(None).source(), RelaySource::Environment);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_variable_the_unit_unsets_but_the_file_holds_refuses_nothing_while_it_stays() {
    // spawn-loop.service unsets SPAWN_GATE_SANDBOX whatever spawn.env holds:
    // the process never has it, the file does, at start and now.
    let (mut reloader, dir) = reloader_from(
        "SPAWN_GATE_SANDBOX=1\n",
        "SPAWN_GATE_SANDBOX=1\nSPAWN_STALL_GATE_SECS=120\n",
    );
    let outcome = reloader.reload(&environment, ANSWERS);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec!["SPAWN_STALL_GATE_SECS"]
        }
    );
    // Changed in the file since, it is a restart's.
    std::fs::write(
        dir.join("spawn.env"),
        "SPAWN_GATE_SANDBOX=2\nSPAWN_STALL_GATE_SECS=120\n",
    )
    .expect("the reload file");
    assert_eq!(
        reloader.reload(&environment, ANSWERS),
        Outcome::Refused {
            keys: vec!["SPAWN_GATE_SANDBOX".to_string()]
        }
    );
    std::fs::remove_dir_all(dir).ok();
}

/// The process environment with `SPAWN_MODEL_PREFLIGHT=strict` in force
/// (the production default mode that must not be bypassed by an empty file
/// assignment), everything else as the fixed test environment.
fn environment_with_strict_preflight(name: &str) -> Option<String> {
    match name {
        "SPAWN_MODEL_PREFLIGHT" => Some("strict".to_string()),
        _ => environment(name),
    }
}

/// Adding an explicit empty `SPAWN_MODEL_PREFLIGHT=` to the reload file
/// while the process env has `strict` must refuse the whole reload: the
/// empty assignment is a present key with a `None` digest, so the comparison
/// against the env's `sha256("strict")` sees a change instead of treating
/// the empty line as "no value".
#[test]
fn an_added_empty_preflight_assignment_refuses_instead_of_shadowing_strict() {
    let dir = crate::storage::tests::scratch("loop-reload-empty-add");
    let file = dir.join("spawn.env");
    std::fs::write(&file, "").expect("the reload file is empty at start");
    let settings = Settings::boot(
        Bounds::default(),
        Disk {
            low_gb: 40,
            ok_gb: 45,
        },
        &environment_with_strict_preflight,
    );
    let mut reloader = Reloader::new(Some(file.clone()), settings);
    std::fs::write(&file, "SPAWN_MODEL_PREFLIGHT=\n")
        .expect("the reload file adds an explicit empty assignment");
    let outcome = reloader.reload(&environment_with_strict_preflight, ANSWERS);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: vec!["SPAWN_MODEL_PREFLIGHT".to_string()]
        }
    );
    assert_eq!(reloader.generation, 0, "nothing swapped");
    std::fs::remove_dir_all(dir).ok();
}

/// Removing an initial explicit `FOO=` (whose `None` digest was in force
/// and shadowed the process env `FOO=bar`) from the reload file must also
/// refuse: the new overlay reads the env value while the base still
/// records the explicit empty assignment.
#[test]
fn removing_an_empty_assignment_that_shadowed_an_env_value_refuses() {
    let dir = crate::storage::tests::scratch("loop-reload-empty-remove");
    let file = dir.join("spawn.env");
    std::fs::write(&file, "FOO=\n").expect("the start file explicitly empties FOO");
    let environment_with_foo = |name: &str| match name {
        "FOO" => Some("bar".to_string()),
        _ => environment(name),
    };
    let settings = Settings::boot(
        Bounds::default(),
        Disk {
            low_gb: 40,
            ok_gb: 45,
        },
        &environment_with_foo,
    );
    let mut reloader = Reloader::new(Some(file.clone()), settings);
    std::fs::write(&file, "# the FOO line is gone\n").expect("the reload file drops FOO");
    let outcome = reloader.reload(&environment_with_foo, ANSWERS);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: vec!["FOO".to_string()]
        }
    );
    assert_eq!(reloader.generation, 0, "nothing swapped");
    std::fs::remove_dir_all(dir).ok();
}
