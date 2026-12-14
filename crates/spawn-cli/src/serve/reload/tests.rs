use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;

use super::{Outcome, Reloader, StreamLimits};
use crate::serve::{Busy, Slots};

const OLD_URL: &str = "postgres://spawn:old-secret@127.0.0.1/spawn";

fn environment(name: &str) -> Option<String> {
    match name {
        "SPAWN_DATABASE_URL" => Some(OLD_URL.to_string()),
        "SPAWN_SERVE_ADDRESS" => Some("127.0.0.1:8787".to_string()),
        _ => None,
    }
}

fn reloader_over(text: &str) -> (Reloader, Arc<Slots>, PathBuf) {
    let dir = crate::storage::tests::scratch("serve-reload");
    let file = dir.join("spawn.env");
    std::fs::write(&file, text).expect("the reload file");
    let limits = StreamLimits::from_lookup(&environment).expect("the start's limits");
    let streams = Slots::with_per_peer(limits.slots, Some(limits.per_peer));
    let reloader = Reloader::new(Some(file), &environment, limits, Some(Arc::clone(&streams)));
    (reloader, streams, dir)
}

fn assert_unchanged_snapshot(reloader: &Reloader, streams: &Arc<Slots>, take: usize) {
    assert_eq!(reloader.generation, 0);
    assert_eq!(
        reloader.limits,
        StreamLimits::from_lookup(&environment).expect("limits")
    );
    let held: Vec<_> = (0..take)
        .map(|_| Slots::take_from(streams, None).expect("slot"))
        .collect();
    assert_eq!(held.len(), take);
}

fn assert_failed_reload_keeps_snapshot(text: &str, check_reason: impl FnOnce(&str)) {
    let (mut reloader, streams, dir) = reloader_over(text);
    let outcome = reloader.reload(&environment);
    let Outcome::Failed { reason } = &outcome else {
        panic!("reload must fail: {outcome:?}");
    };
    check_reason(reason);
    assert_unchanged_snapshot(&reloader, &streams, 2);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_reload_that_changes_a_setting_taken_at_start_is_refused_and_swaps_nothing() {
    let (mut reloader, streams, dir) = reloader_over(
        "SPAWN_DATABASE_URL=postgres://spawn:new-secret@127.0.0.1/spawn\nSPAWN_SERVE_SSE_SLOTS=2\n",
    );
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: vec!["SPAWN_DATABASE_URL"]
        }
    );
    let line = outcome.line();
    assert!(
        line.starts_with("config.reload_refused keys=SPAWN_DATABASE_URL ")
            && !line.contains("secret")
            && !line.contains("postgres"),
        "key names only, never a value: {line}"
    );
    assert_unchanged_snapshot(&reloader, &streams, 3);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_valid_reload_swaps_the_stream_limits_in_place() {
    let (mut reloader, streams, dir) = reloader_over(&format!(
        "# the unit's file\nSPAWN_DATABASE_URL={OLD_URL}\nSPAWN_SERVE_SSE_SLOTS = 3\nSPAWN_SERVE_STREAMS_PER_PEER='1'\n"
    ));
    let before = Slots::take_from(&streams, None).expect("slot before reload");
    let outcome = reloader.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec!["SPAWN_SERVE_SSE_SLOTS", "SPAWN_SERVE_STREAMS_PER_PEER"]
        }
    );
    assert_eq!(
        outcome.line(),
        "config.reloaded generation=1 keys=SPAWN_SERVE_SSE_SLOTS,SPAWN_SERVE_STREAMS_PER_PEER"
    );
    let far = Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)));
    let one = Slots::take_from(&streams, far).expect("far address slot");
    assert_eq!(Slots::take_from(&streams, far).err(), Some(Busy::Peer));
    let last = Slots::take_from(&streams, None).expect("third slot");
    assert_eq!(Slots::take_from(&streams, None).err(), Some(Busy::All));
    drop((before, one, last));
    assert_eq!(
        reloader.reload(&environment),
        Outcome::Reloaded {
            generation: 2,
            keys: vec![]
        }
    );
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_reload_that_cannot_be_read_or_parsed_fails_and_keeps_the_settings() {
    let (mut reloader, streams, dir) =
        reloader_over("SPAWN_SERVE_SSE_SLOTS=4\nSPAWN_SERVE_STREAMS_PER_PEER=lots-of-them\n");
    let outcome = reloader.reload(&environment);
    let Outcome::Failed { reason } = &outcome else {
        panic!("invalid value must fail reload: {outcome:?}");
    };
    assert!(
        reason.contains("SPAWN_SERVE_STREAMS_PER_PEER") && !reason.contains("lots-of-them"),
        "the key and its rule, never the value: {reason}"
    );
    std::fs::remove_dir_all(&dir).ok();
    assert!(matches!(
        reloader.reload(&environment),
        Outcome::Failed { .. }
    ));
    let mut unnamed = Reloader::new(None, &environment, reloader.limits, None);
    assert!(matches!(
        unnamed.reload(&environment),
        Outcome::Failed { reason } if reason.contains("SPAWN_RELOAD_FILE")
    ));
    assert_eq!((reloader.generation, unnamed.generation), (0, 0));
    assert_unchanged_snapshot(&reloader, &streams, 5);
}

#[test]
fn a_nul_in_a_comment_fails_the_reload_and_keeps_the_snapshot() {
    assert_failed_reload_keeps_snapshot(
        "# the unit's file\u{0} for now\nSPAWN_SERVE_SSE_SLOTS=1\n",
        |reason| {
            assert!(
                reason.contains("line 1") && reason.contains("control character"),
                "{reason}"
            );
            assert!(
                !reason.contains("for now"),
                "the rule, never the line: {reason}"
            );
        },
    );
}

#[test]
fn a_unicode_noncharacter_fails_the_reload_and_keeps_the_snapshot() {
    assert_failed_reload_keeps_snapshot(
        "SPAWN_UNRELATED=s3cr\u{FDD0}etv4lue\nSPAWN_SERVE_SSE_SLOTS=1\n",
        |reason| {
            assert!(
                reason.contains("line 1") && reason.contains("noncharacter"),
                "{reason}"
            );
            assert!(
                !reason.contains("s3cr")
                    && !reason.contains("etv4lue")
                    && !reason.contains("SPAWN_UNRELATED"),
                "the rule, never the line: {reason}"
            );
        },
    );
}

#[test]
fn the_start_refuses_limits_out_of_range() {
    let lookup = |key: &str| match key {
        "SPAWN_SERVE_SSE_SLOTS" => Some("8".to_string()),
        "SPAWN_SERVE_STREAMS_PER_PEER" => Some("9".to_string()),
        _ => None,
    };
    let error = StreamLimits::from_lookup(&lookup).expect_err("more per address than slots");
    assert!(error.contains("from 1 to 8"), "{error}");
    let small = |key: &str| (key == "SPAWN_SERVE_SSE_SLOTS").then(|| "4".to_string());
    assert_eq!(
        StreamLimits::from_lookup(&small),
        Ok(StreamLimits {
            slots: 4,
            per_peer: 4
        })
    );
}

#[test]
fn sse_max_slots_canonical_name_and_alias_precedence() {
    assert_eq!(super::SSE_MAX_SLOTS_ENV, "SPAWN_SSE_MAX_SLOTS");
    assert_eq!(crate::serve::stream::SSE_SLOTS, 64);

    let single = |name: &'static str, val: &'static str| {
        move |key: &str| (key == name).then(|| val.to_string())
    };
    assert_eq!(
        StreamLimits::from_lookup(&single("SPAWN_SSE_MAX_SLOTS", "128")),
        Ok(StreamLimits {
            slots: 128,
            per_peer: 16
        })
    );
    assert_eq!(
        StreamLimits::from_lookup(&single("SPAWN_SERVE_SSE_SLOTS", "32")),
        Ok(StreamLimits {
            slots: 32,
            per_peer: 16
        })
    );
    let both = |key: &str| match key {
        "SPAWN_SSE_MAX_SLOTS" => Some("200".to_string()),
        "SPAWN_SERVE_SSE_SLOTS" => Some("8".to_string()),
        _ => None,
    };
    assert_eq!(
        StreamLimits::from_lookup(&both),
        Ok(StreamLimits {
            slots: 200,
            per_peer: 16
        })
    );
    assert_eq!(
        StreamLimits::from_lookup(&|_| None),
        Ok(StreamLimits {
            slots: 64,
            per_peer: 16
        })
    );
}

#[test]
fn sse_max_slots_rejects_zero_negative_and_absurd_values() {
    for bad in ["0", "-1", "-64", "lots", "4097", "999999999999999999999"] {
        let lookup = |key: &str| (key == "SPAWN_SSE_MAX_SLOTS").then(|| bad.to_string());
        let error =
            StreamLimits::from_lookup(&lookup).expect_err(&format!("{bad:?} must be rejected"));
        assert_eq!(
            error,
            "SPAWN_SSE_MAX_SLOTS must be a whole number from 1 to 4096"
        );
    }
    let alias_zero = |key: &str| (key == "SPAWN_SERVE_SSE_SLOTS").then(|| "0".to_string());
    assert_eq!(
        StreamLimits::from_lookup(&alias_zero).expect_err("alias 0 rejected"),
        "SPAWN_SERVE_SSE_SLOTS must be a whole number from 1 to 4096"
    );
    let max = |key: &str| (key == "SPAWN_SSE_MAX_SLOTS").then(|| "4096".to_string());
    assert_eq!(
        StreamLimits::from_lookup(&max)
            .expect("4096 accepted")
            .slots,
        4096
    );
}

#[test]
fn the_ipc_core_reload_names_no_stream_key_it_does_not_apply() {
    let dir = crate::storage::tests::scratch("serve-reload-ipc");
    let file = dir.join("spawn.env");
    std::fs::write(
        &file,
        "SPAWN_SERVE_SSE_SLOTS=3\nSPAWN_SERVE_STREAMS_PER_PEER=1\n",
    )
    .expect("write");
    let limits = StreamLimits::from_lookup(&environment).expect("limits");
    let mut core = Reloader::new(Some(file), &environment, limits, None);
    let outcome = core.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec![]
        }
    );
    assert_eq!(outcome.line(), "config.reloaded generation=1 keys=none");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_reload_that_changes_a_startup_only_path_is_refused() {
    for key in [
        "CREDENTIALS_DIRECTORY",
        "HC_SOCKET",
        "SPAWN_FEATURE_COVERAGE_SNAPSHOT",
        "SPAWN_FEATURE_REGISTRY",
        "SPAWN_FEATURE_ROOT",
        "SPAWN_WEB_DIR",
    ] {
        let (mut reloader, _streams, dir) = reloader_over(&format!("{key}=/elsewhere\n"));
        assert_eq!(
            reloader.reload(&environment),
            Outcome::Refused { keys: vec![key] },
            "{key}"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}

#[test]
fn a_reload_file_systemd_could_read_otherwise_fails_and_names_no_path() {
    assert_failed_reload_keeps_snapshot(
        "SPAWN_SERVE_TOKEN_NOTE=\"first\nSPAWN_SERVE_SSE_SLOTS=1\nlast\"\n",
        |reason| {
            assert!(
                reason.starts_with("SPAWN_RELOAD_FILE line 1: ") && !reason.contains("SSE_SLOTS"),
                "{reason}"
            );
        },
    );
    let hidden = PathBuf::from("/nonexistent/s3cr3t-reload-dir/spawn.env");
    let limits = StreamLimits::from_lookup(&environment).expect("limits");
    let mut unreadable = Reloader::new(Some(hidden), &environment, limits, None);
    let outcome = unreadable.reload(&environment);
    assert_eq!(
        outcome,
        Outcome::Failed {
            reason: "SPAWN_RELOAD_FILE cannot be read (NotFound)".to_string()
        }
    );
    assert!(!outcome.line().contains("s3cr3t"), "{}", outcome.line());
}
