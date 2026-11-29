#![cfg(test)]

use serde_json::{Value, json};

use crate::mission::TaskState;

use super::{
    ControlRecord, ControlRecordKind, GateOutcome, GateVerdict, GateVerdictClass, HostRetry, gated,
    gated_mission_stream, invariant_err, replay_task_episodes,
};

const ALL_VERDICTS: [(&str, GateVerdictClass); 8] = [
    ("accepted", GateVerdictClass::Code),
    ("rejected", GateVerdictClass::Code),
    ("conflict", GateVerdictClass::Code),
    ("incompatible", GateVerdictClass::Code),
    ("aborted", GateVerdictClass::Infrastructure),
    ("no_room", GateVerdictClass::Infrastructure),
    ("host_fault", GateVerdictClass::Infrastructure),
    ("stale", GateVerdictClass::Superseded),
];

const ALL_CLASSES: [GateVerdictClass; 3] = [
    GateVerdictClass::Code,
    GateVerdictClass::Infrastructure,
    GateVerdictClass::Superseded,
];

/// Each verdict reads as its own variant, with no class (a record from
/// before classes) or its own; every other class is refused, by
/// `outcome` and the strict parser alike: 8 of the 32 pairs plus the 8
/// classless records read, the other 16 do not.
#[test]
fn every_verdict_reads_as_its_variant_and_refuses_every_other_class() {
    let mut read = 0;
    for (verdict, class) in ALL_VERDICTS {
        let bare = gated(json!({"id": 1, "verdict": verdict}));
        let outcome = bare.outcome().expect("a classless record reads");
        assert_eq!(outcome.verdict().as_str(), verdict);
        assert_eq!(outcome.class(), class, "{verdict}");
        read += 1;
        for other in ALL_CLASSES {
            let value = json!({"type": "task.gated", "id": 1, "verdict": verdict, "class": other});
            let record = gated(value.clone());
            if other == class {
                assert_eq!(record.outcome(), Ok(outcome), "{verdict}");
                ControlRecord::from_value_strict(&value).expect("strict");
                read += 1;
            } else {
                let want = format!(
                    "verdict `{verdict}` expects class `{}`, not `{other:?}`",
                    serde_json::to_string(&class).unwrap()
                );
                assert_eq!(
                    record.outcome(),
                    Err(invariant_err("task.gated", want.clone()))
                );
                assert_eq!(
                    ControlRecord::from_value_strict(&value),
                    Err(invariant_err("task.gated", want))
                );
            }
        }
    }
    assert_eq!(read, 16);
}

#[test]
fn each_variant_carries_what_its_readers_use() {
    let accepted = gated(
        json!({"id": 1, "verdict": "accepted", "candidate": "c2", "metric": "7", "note": "ignored"}),
    );
    assert_eq!(
        accepted.outcome(),
        Ok(GateOutcome::Accepted {
            candidate: Some("c2"),
            metric: Some("7")
        })
    );
    for (verdict, want) in [
        ("rejected", GateOutcome::Rejected { note: Some("why") }),
        ("conflict", GateOutcome::Conflict { note: Some("why") }),
        (
            "incompatible",
            GateOutcome::Incompatible { note: Some("why") },
        ),
    ] {
        assert_eq!(
            gated(json!({"id": 1, "verdict": verdict, "note": "why"})).outcome(),
            Ok(want)
        );
    }
    assert_eq!(
        gated(json!({"id": 1, "verdict": "aborted", "evidence": "parameter_error"})).outcome(),
        Ok(GateOutcome::Aborted)
    );
    assert_eq!(
        gated(json!({"id": 1, "verdict": "stale", "scenario_names": ["a.sh"]})).outcome(),
        Ok(GateOutcome::Stale)
    );
    assert_eq!(
        gated(json!({"id": 1, "verdict": "no_room"})).outcome(),
        Ok(GateOutcome::NoRoom { escalate: false })
    );
    assert_eq!(
        gated(json!({"id": 1, "verdict": "no_room", "escalate": true})).outcome(),
        Ok(GateOutcome::NoRoom { escalate: true })
    );
    // `escalate` was written on host faults and no_room only, but other
    // records never relied on its absence: it is read, not refused.
    assert!(
        gated(json!({"id": 1, "verdict": "accepted", "escalate": false}))
            .outcome()
            .is_ok()
    );
}

/// A host fault's retry: none on a record from before backoffs, the
/// backoff alone before the store adds `due_ms`, both after; `due_ms`
/// alone or a negative backoff are refused.
#[test]
fn a_host_faults_retry_reads_and_its_impossible_shapes_are_refused() {
    let host = |extra: Value| {
        let mut value = json!({"id": 1, "verdict": "host_fault"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        gated(value)
    };
    let fault = |retry, escalate, parked| GateOutcome::HostFault {
        retry,
        escalate,
        parked,
    };
    assert_eq!(host(json!({})).outcome(), Ok(fault(None, false, false)));
    assert_eq!(
        host(json!({"backoff_ms": 600_000})).outcome(),
        Ok(fault(
            Some(HostRetry {
                backoff_ms: 600_000,
                due_ms: None
            }),
            false,
            false
        ))
    );
    assert_eq!(
        host(json!({"backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64, "escalate": true}))
            .outcome(),
        Ok(fault(
            Some(HostRetry {
                backoff_ms: 600_000,
                due_ms: Some(1_793_930_000_000)
            }),
            true,
            false
        ))
    );
    assert_eq!(
        host(
            json!({"backoff_ms": 0, "parked": true, "escalate": true, "evidence": "load_sensitive_parked"})
        )
        .outcome(),
        Ok(fault(
            Some(HostRetry {
                backoff_ms: 0,
                due_ms: None
            }),
            true,
            true
        ))
    );
    assert_eq!(
        host(json!({"due_ms": 5})).outcome(),
        Err(invariant_err("task.gated", "`due_ms` without `backoff_ms`"))
    );
    assert_eq!(
        host(json!({"backoff_ms": -1})).outcome(),
        Err(invariant_err(
            "task.gated",
            "`backoff_ms` must not be negative"
        ))
    );
}

/// `backoff_ms`, `due_ms`, `parked` and `alert` were only ever written on
/// a host fault (`integrate/verdicts.rs`, `spawn_integrator_record`): on
/// any other verdict the record is refused.
#[test]
fn a_host_faults_own_fields_on_another_verdict_are_refused() {
    let fields = [
        ("backoff_ms", json!(1000)),
        ("due_ms", json!(5)),
        ("parked", json!(true)),
        ("alert", json!(false)),
    ];
    let mut refused = 0;
    for (verdict, _) in ALL_VERDICTS.iter().filter(|(v, _)| *v != "host_fault") {
        for (field, value) in &fields {
            let mut record = json!({"type": "task.gated", "id": 1, "verdict": verdict});
            record[*field] = value.clone();
            let want = invariant_err(
                "task.gated",
                format!("`{field}` belongs to a host_fault verdict, not `{verdict}`"),
            );
            assert_eq!(gated(record.clone()).outcome(), Err(want.clone()));
            assert_eq!(ControlRecord::from_value_strict(&record), Err(want));
            refused += 1;
        }
    }
    assert_eq!(refused, 7 * 4);
}

/// Records shaped as the integrator writes them (`integrate/verdicts.rs`)
/// pass the strict parser, and their wire bytes round-trip unchanged.
#[test]
fn records_as_the_integrator_writes_them_read_and_round_trip() {
    let records = [
        json!({"type": "task.gated", "id": 7, "verdict": "accepted", "class": "code", "revision": 0,
               "base": "b", "candidate": "c", "metric": "12", "scenarios": 2, "scenario_names": ["a.sh", "b.sh"]}),
        json!({"type": "task.gated", "id": 7, "verdict": "rejected", "class": "code", "revision": 0,
               "note": "regression", "log": "/l"}),
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault", "class": "infrastructure",
               "revision": 0, "evidence": "base_disagrees", "scenario": "011.sh", "exits": [1, 0],
               "base_disagrees": 1, "alert": false, "escalate": false, "backoff_ms": 16_000,
               "due_ms": 1_793_930_000_000_i64}),
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault", "class": "infrastructure",
               "revision": 0, "evidence": "load_sensitive_parked", "scenario": "x.sh",
               "pushed": "0123abc", "sensitive": ["x.sh"], "parked": true, "escalate": true,
               "backoff_ms": 0}),
        json!({"type": "task.gated", "id": 7, "verdict": "no_room", "class": "infrastructure",
               "revision": 0, "check": "disk", "measured": "1", "threshold": "2", "free_kb": 1,
               "min_gb": 2, "tmpdir": "/data/tmp", "log": "! gate: short", "escalate": true}),
        json!({"type": "task.gated", "id": 7, "verdict": "aborted", "class": "infrastructure",
               "revision": 0, "reason": "the gate failed: x", "evidence": "parameter_error"}),
        json!({"type": "task.gated", "id": 7, "verdict": "stale", "class": "superseded",
               "revision": 0, "found": "discarded", "scenario_names": []}),
    ];
    for value in records {
        let parsed = ControlRecord::from_value_strict(&value).expect("strict");
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            value,
            "wire unchanged"
        );
        let ControlRecord::TaskGated(record) = parsed else {
            panic!()
        };
        assert_eq!(record.outcome().unwrap().verdict(), record.verdict);
    }
}

/// Replay moves an episode only on a record that reads: a refused one
/// (no writer made one) is a stage, never a verdict.
#[test]
fn replay_moves_nothing_on_a_record_that_does_not_read() {
    let mut stream = gated_mission_stream();
    let index = stream.iter().position(|(seq, _, _)| *seq == 18).unwrap();
    let mut accepted = json!({"type": "task.gated", "id": 20, "verdict": "accepted", "revision": 2,
                              "base": "b0", "candidate": "c2", "class": "infrastructure"});
    stream[index].2 = ControlRecord::from_value(&accepted).expect("loose parse");
    stream.truncate(index + 1);
    let episodes = replay_task_episodes(&stream);
    assert_eq!(
        episodes[0].state,
        TaskState::Reported,
        "not moved to landing"
    );
    assert_eq!(episodes[0].last_gate_verdict, Some(GateVerdict::Conflict));
    assert_eq!(episodes[0].gate_verdicts.len(), 3);
    assert_eq!(
        episodes[0].stages.last().unwrap().kind,
        ControlRecordKind::TaskGated
    );
    accepted["class"] = json!("code");
    stream[index].2 = ControlRecord::from_value(&accepted).unwrap();
    let episodes = replay_task_episodes(&stream);
    assert_eq!(episodes[0].state, TaskState::Landing);
    assert_eq!(episodes[0].candidate.as_deref(), Some("c2"));
}
