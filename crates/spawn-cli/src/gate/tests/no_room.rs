#![cfg(test)]

use super::{FakeGate, GateFailure, Shortfall, path_only};
use std::path::Path;

const NO_ROOM_FACT: &str = r#"{"no_room":true,"free_kb":2097152,"min_gb":10,"tmpdir":"/data/tmp"}"#;

#[test]
fn exit_5_with_the_no_room_fact_is_no_room() {
    let gate = FakeGate::new(&format!(
        "echo 'gate: 2.0 GiB free' >&2\necho '{NO_ROOM_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 5\n"
    ));
    let Err(GateFailure::NoRoom {
        short:
            Shortfall::Disk {
                free_kb,
                min_gb,
                tmpdir,
            },
        log,
    }) = gate.judge(&path_only())
    else {
        panic!("no room is its own outcome");
    };
    assert_eq!(
        (free_kb, min_gb, tmpdir.as_str()),
        (2_097_152, 10, "/data/tmp")
    );
    assert!(log.contains("! gate: 2.0 GiB free"), "{log}");
}

/// A scenario run that gave up waiting for a host scenario slot: the
/// same no-room class, its own check, measure and threshold.
#[test]
fn exit_5_with_the_slot_fact_is_no_room_for_the_slot() {
    let fact = r#"{"no_room":true,"check":"host scenario slot","waited_ms":1800000,"budget":2}"#;
    let gate = FakeGate::new(&format!("echo '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit 5\n"));
    let Err(GateFailure::NoRoom {
        short: Shortfall::Slot { waited_ms, budget },
        ..
    }) = gate.judge(&path_only())
    else {
        panic!("a slot wait is no room");
    };
    assert_eq!((waited_ms, budget), (1_800_000, 2));
}

/// The fact reached stdout but not the file (a full disk): the slot
/// shape survives the fallback, where a disk measure would be wrong.
#[test]
fn exit_5_with_the_fact_on_stdout_alone_keeps_its_slot_shape() {
    let fact = r#"{"no_room":true,"check":"host scenario slot","waited_ms":2000,"budget":1}"#;
    let gate = FakeGate::new(&format!("echo '{fact}'\nexit 5\n"));
    // Room to spare by measure: the slot fact still decides.
    let Err(GateFailure::NoRoom {
        short: Shortfall::Slot { waited_ms, budget },
        log,
    }) = gate.judge_room(&path_only(), &std::env::temp_dir(), Some(u64::MAX))
    else {
        panic!("the printed fact keeps the slot shape");
    };
    assert_eq!((waited_ms, budget), (2_000, 1));
    assert!(log.contains("host scenario slot"), "{log}");
}

#[test]
fn exit_5_without_the_fact_is_an_abort() {
    // A bare status, a status with a verdict instead, or a fact that
    // names no directory: nothing recorded says "no room".
    for body in [
        "exit 5\n".to_string(),
        "echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\nexit 5\n".to_string(),
        "echo '{\"no_room\":true,\"free_kb\":1,\"min_gb\":10}' >\"$SPAWN_GATE_VERDICT\"\nexit 5\n"
            .to_string(),
        "echo '{\"no_room\":true,\"free_kb\":\"lots\",\"min_gb\":10,\"tmpdir\":\"/t\"}' \
         >\"$SPAWN_GATE_VERDICT\"\nexit 5\n"
            .to_string(),
    ] {
        let gate = FakeGate::new(&body);
        assert!(
            matches!(
                // Room to spare, whatever this host has.
                gate.judge_room(&path_only(), &std::env::temp_dir(), Some(u64::MAX)),
                Err(GateFailure::Aborted { ref reason, .. }) if reason.contains("exit status: 5")
            ),
            "{body}"
        );
    }
}

/// A TMPDIR at 0 bytes free: this process cannot even make its private
/// directory. It measures the directory itself, and records no room only
/// when the measure is under the floor.
#[test]
fn no_private_directory_on_a_full_disk_is_no_room_by_measure() {
    let gate = FakeGate::new("exit 0\n");
    let full = Path::new("/nonexistent/full-tmp");
    let Err(GateFailure::NoRoom {
        short:
            Shortfall::Disk {
                free_kb,
                min_gb,
                tmpdir,
            },
        log,
    }) = gate.judge_room(&path_only(), full, Some(0))
    else {
        panic!("a full disk is no room");
    };
    assert_eq!((free_kb, min_gb), (0, 10), "the default floor");
    assert_eq!(tmpdir, "/nonexistent/full-tmp");
    assert!(
        log.contains("cannot create the gate's private directory"),
        "{log}"
    );
    // The same failure with room to spare, or unmeasurable: an abort.
    for measured in [Some(11 * 1_048_576), None] {
        assert!(
            matches!(
                gate.judge_room(&path_only(), full, measured),
                Err(GateFailure::Failed(_))
            ),
            "{measured:?}"
        );
    }
}

/// The gate exits 5 but could not write its fact (a full disk): the
/// integrator measures the gate's TMPDIR against the gate's floor.
#[test]
fn exit_5_without_a_fact_is_no_room_only_by_measure() {
    let gate = FakeGate::new("exit 5\n");
    let parent = std::env::temp_dir();
    let env = |floor: &str| {
        let mut env = path_only();
        env.push(("TMPDIR".to_string(), "/data/full".to_string()));
        env.push(("SPAWN_GATE_MIN_FREE_GB".to_string(), floor.to_string()));
        env
    };
    let Err(GateFailure::NoRoom {
        short:
            Shortfall::Disk {
                free_kb,
                min_gb,
                tmpdir,
            },
        log,
    }) = gate.judge_room(&env("4"), &parent, Some(0))
    else {
        panic!("exit 5 on a full TMPDIR is no room");
    };
    assert_eq!((free_kb, min_gb, tmpdir.as_str()), (0, 4, "/data/full"));
    assert!(log.contains("no readable no-room fact"), "{log}");
    for (floor, measured) in [("4", Some(4 * 1_048_576)), ("4", None), ("lots", Some(0))] {
        assert!(
            matches!(
                gate.judge_room(&env(floor), &parent, measured),
                Err(GateFailure::Aborted { .. })
            ),
            "floor {floor}, measured {measured:?}: an abort"
        );
    }
    // Any other exit, on the same full disk, still counts.
    let other = FakeGate::new("exit 3\n");
    assert!(matches!(
        other.judge_room(&env("4"), &parent, Some(0)),
        Err(GateFailure::Aborted { .. })
    ));
}

#[test]
fn the_no_room_fact_with_another_status_is_an_abort() {
    // Exit 3 is every other refusal to start (a missing bind directory,
    // a bad floor): it counts, whatever the file says.
    for status in [0, 3] {
        let gate = FakeGate::new(&format!(
            "echo '{NO_ROOM_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit {status}\n"
        ));
        assert!(
            matches!(gate.judge(&path_only()), Err(GateFailure::Aborted { .. })),
            "exit {status}"
        );
    }
}
