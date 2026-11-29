#![cfg(test)]

use serde_json::{Value, json};

use super::{ControlRecord, TaskOrigin, invariant_err};

/// A `task.assigned` as each of its four writers (`schema.sql`) records
/// it, from the owner's first assignment with every routing field to the
/// integrator's continuation: it reads through the strict parse, writes
/// back the same JSON, and says where its task comes from.
#[test]
fn task_assigned_records_read_as_their_writers_wrote_them_and_write_back_unchanged() {
    let base = |id: i64, kind: &str, created_by: &str| {
        json!({"type": "task.assigned", "id": id, "mission_id": 4, "kind": kind,
               "agent_id": format!("agent_worker_task_{id}"),
               "session_id": format!("session_worker_task_{id}"),
               "brief": "make the gate green", "model": "default",
               "created_by": created_by})
    };
    let with = |mut record: Value, fields: Value| {
        for (key, value) in fields.as_object().expect("fields") {
            record[key] = value.clone();
        }
        record
    };
    let routed = json!({"difficulty": "l3", "preset_id": "topdown-l3-fable",
                        "tier_role": "top-decision", "execution_profile": "fable-5-2",
                        "classification": {"grade": "l3", "by": "classifier"},
                        "engine": "claude", "model_label": "claude-fable-5-2"});
    let carried = json!({"objective": 210, "scenario": "gate", "difficulty": "l1",
                         "preset_id": "mid-a", "first_preset_id": "small",
                         "quality_rejections": 2});
    let cases = [
        (base(7, "resident", "human"), TaskOrigin::New),
        (
            with(base(8, "resident", "spawn_supervisor"), routed.clone()),
            TaskOrigin::New,
        ),
        (
            with(
                base(9, "ephemeral", "human"),
                json!({"duplicate_of": 8, "pinned": true}),
            ),
            TaskOrigin::Duplicate { of: 8 },
        ),
        (
            with(
                with(base(10, "ephemeral", "human"), carried.clone()),
                json!({"reissue_of": 9}),
            ),
            TaskOrigin::Reissue { of: 9 },
        ),
        (
            with(
                with(base(11, "ephemeral", "human"), carried.clone()),
                json!({"reassign_of": 10}),
            ),
            TaskOrigin::Reassign { of: 10 },
        ),
        (
            with(
                with(base(12, "ephemeral", "spawn-integrate"), carried),
                json!({"continues": 11, "tier_role": "mechanical-offload"}),
            ),
            TaskOrigin::Continuation { of: 11 },
        ),
    ];
    for (wire, origin) in cases {
        let record = ControlRecord::from_value_strict(&wire)
            .unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(record.to_value().expect("serializes"), wire, "round trip");
        assert_eq!(
            serde_json::to_string(&record.to_value().expect("serializes")).expect("text"),
            serde_json::to_string(&wire).expect("text"),
            "the same JSON text"
        );
        let ControlRecord::TaskAssigned(assigned) = record else {
            panic!("{wire} is a task.assigned");
        };
        assert_eq!(assigned.origin(), Ok(origin), "{wire}");
        assert_eq!(
            origin.of(),
            wire.get("duplicate_of")
                .or(wire.get("reissue_of"))
                .or(wire.get("reassign_of"))
                .or(wire.get("continues"))
                .and_then(Value::as_i64)
        );
    }
}

/// Every pair of lineage fields names two earlier tasks, which no writer
/// ever recorded: the view and the strict parse refuse it, and the
/// compatible parse still reads the record.
#[test]
fn a_task_assigned_names_at_most_one_earlier_task() {
    let lineage = ["duplicate_of", "reissue_of", "reassign_of", "continues"];
    for (i, first) in lineage.iter().enumerate() {
        for second in &lineage[i + 1..] {
            let mut wire = json!({"type": "task.assigned", "id": 9, "mission_id": 4,
                                  "kind": "ephemeral", "agent_id": "a", "session_id": "s",
                                  "brief": "b"});
            wire[*first] = json!(7);
            wire[*second] = json!(8);
            let error = ControlRecord::from_value_strict(&wire).expect_err("two origins");
            let says = format!("`{first}` and `{second}` name two earlier tasks");
            assert!(error.to_string().contains(&says), "{wire}: {error}");
            let Ok(super::CompatControlRecord::Known(record)) =
                ControlRecord::from_value_compat(&wire)
            else {
                panic!("{wire} reads compatibly");
            };
            let ControlRecord::TaskAssigned(assigned) = *record else {
                panic!("{wire} is a task.assigned");
            };
            assert_eq!(assigned.origin(), Err(invariant_err("task.assigned", says)));
        }
    }
}
