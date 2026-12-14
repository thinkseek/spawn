//! Coordinator view contract tests: wake cap, byte-identical determinism across folds/restarts/order,
//! drift ordering, merged-rebase clearing, DAG projection, and bounded owner notes (#423).

use serde_json::{Value, json};
use spawn_core::coord::{Sha256, WAKE_CAP};

use super::{CoordinatorView, DECISIONS, MISSIONS, OWNER_NOTES, ViewInputs};

fn digest(label: &str) -> String {
    Sha256::of(label.as_bytes()).to_string()
}

fn store_json(tasks: i64) -> Value {
    let tasks: Vec<Value> = (1..=tasks)
        .map(|id| {
            let handoff = (id % 3 == 0).then(|| {
                json!({
                    "digest": digest(&format!("handoff {id}")),
                    "outcome": if id % 6 == 0 {
                        json!({"type": "blocked", "on": [{"type": "dependency", "task": id - 1}]})
                    } else {
                        json!({"type": "done"})
                    },
                    "open": []
                })
            });
            json!({
                "id": id, "mission": 1 + id % 4,
                "state": if id % 7 == 0 { "reported" } else { "delivered" },
                "session_id": format!("session_worker_{id}"), "revisions": id % 3,
                "predecessor": (id % 11 == 0).then_some(id - 10),
                "contract": {"revision": 1 + id % 2, "digest": digest(&format!("contract {id}"))},
                "leases": [
                    {"kind": "dir", "path": format!("crates/spawn-cli/src/area_{id}"), "mode": "exclusive"},
                    {"kind": "file", "path": "docs/feature-map/registry.json", "mode": "shared"},
                    {"kind": "file", "path": format!("docs/notes/{id}.md"), "mode": "shared"},
                ],
                "handoff": handoff,
                "drift": match id % 5 {
                    0 if id % 10 == 0 => json!({"action": "replan", "merged": false}),
                    0 => json!({"action": "rebase", "merged": false}),
                    _ => Value::Null,
                },
            })
        })
        .collect();
    let decisions: Vec<Value> = (1..=40)
        .map(|n| json!({"digest": digest(&format!("decision {n}")), "about": "mission", "about_id": 1 + n % 4, "text": format!("Decision {n}: {}", "keep it small. ".repeat(20)), "event": 1000 + n}))
        .collect();
    let missions: Vec<Value> = (1..=20)
        .map(|id| json!({"id": id, "state": "active", "text": "a mission ".repeat(40)}))
        .collect();
    json!({"tasks": tasks, "decisions": decisions, "missions": missions, "escalations": ["session_worker_3 stall-3-activity-1", "missions mission-9"]})
}

fn inputs(value: &Value) -> ViewInputs {
    serde_json::from_value(value.clone()).unwrap()
}
fn open_task_lines(text: &str) -> Vec<&str> {
    text.lines()
        .skip_while(|l| !l.starts_with("Open tasks"))
        .skip(1)
        .take_while(|l| l.starts_with('#'))
        .collect()
}
fn owner_lines(text: &str) -> Vec<&str> {
    text.lines()
        .skip_while(|l| !l.starts_with("Already told the owner"))
        .skip(1)
        .take_while(|l| !l.starts_with("Left out:"))
        .collect()
}
fn footer(text: &str) -> &str {
    text.lines().last().unwrap()
}

#[test]
fn large_fleet_determinism_caps_ordering_and_dag_contract() {
    let value = store_json(200);
    let first = CoordinatorView::of(&inputs(&value));
    assert!(first.text.len() <= WAKE_CAP);
    assert_eq!(CoordinatorView::of(&inputs(&value)), first);
    let restarted: Value = serde_json::from_str(&serde_json::to_string(&value).unwrap()).unwrap();
    assert_eq!(CoordinatorView::of(&inputs(&restarted)), first);
    let mut shuffled = value.clone();
    for key in ["tasks", "decisions", "missions", "escalations"] {
        shuffled[key].as_array_mut().unwrap().reverse();
    }
    assert_eq!(CoordinatorView::of(&inputs(&shuffled)), first);
    assert_eq!(
        (first.digest, first.tag()),
        (
            Sha256::of(first.text.as_bytes()),
            format!("context {}", first.digest)
        )
    );

    assert!(
        first
            .text
            .starts_with("Spawn coordinator view, rebuilt from the log: 200 open task(s)")
    );
    assert!(
        first
            .text
            .lines()
            .filter(|l| l.contains(" mission:"))
            .count()
            <= DECISIONS
    );
    let shown_m = first
        .text
        .lines()
        .filter(|l| l.starts_with('#') && l.contains(" active: «"))
        .count();
    assert!(shown_m <= MISSIONS);
    let ft = footer(&first.text);
    assert!(
        ft.starts_with("Left out: ")
            && !ft.starts_with("Left out: 0 task(s)")
            && ft.contains(&format!("{} mission(s)", 20 - shown_m))
    );

    let tasks = open_task_lines(&first.text);
    assert!(tasks[0].starts_with("#10 ") && tasks[0].ends_with("drift replan"));
    assert_eq!(
        tasks
            .iter()
            .take_while(|l| l.ends_with("drift replan"))
            .count(),
        20
    );

    let small = CoordinatorView::of(&inputs(&store_json(3)));
    assert!(small.text.contains("Open tasks (3 of 3):"));
    assert!(
        small.text.contains("#3 waits on #2 (dependency)") || small.text.contains("handoff done")
    );
    assert!(
        small
            .text
            .contains("Left out: 0 task(s), 0 edge(s), 0 review(s), 0 escalation(s)")
    );
    assert!(
        small
            .text
            .contains("DAG: 1 wave(s), max width 3, critical path 1, 0 lease conflict(s)")
    );
    assert!(
        CoordinatorView::of(&inputs(&store_json(6)))
            .text
            .contains("DAG: 2 wave(s), max width 5, critical path 2, 0 lease conflict(s)")
    );

    let empty = CoordinatorView::of(&ViewInputs::default());
    assert!(empty.text.contains("0 open task(s)") && empty.text.len() < 1024);
    assert!(
        empty.text.contains("Already told the owner (0 of 0):")
            && footer(&empty.text).contains("0 owner note(s)")
    );
}

#[test]
fn merged_rebase_and_owner_notes_contract() {
    let mk = |id: i64, drift: Value| json!({"id": id, "mission": 1, "state": "delivered", "session_id": format!("session_worker_{id}"), "drift": drift});
    let read = inputs(&json!({"tasks": [
        mk(1, Value::Null),
        mk(2, json!({"action": "rebase", "merged": true})),
        mk(3, json!({"action": "rebase", "merged": false})),
        mk(4, json!({"action": "replan", "merged": true})),
    ]}));
    assert_eq!(
        read.tasks
            .iter()
            .map(super::ViewTask::pending_drift)
            .collect::<Vec<_>>(),
        [None, None, Some("rebase"), Some("replan")]
    );
    let view = CoordinatorView::of(&read);
    let lines = open_task_lines(&view.text);
    assert!(lines[0].starts_with("#4 ") && lines[0].ends_with("drift replan"));
    assert!(lines[1].starts_with("#3 ") && lines[1].ends_with("drift rebase"));
    let merged = lines.iter().find(|l| l.starts_with("#2 ")).unwrap();
    assert!(
        !merged.contains("drift")
            && lines[2..] == ["#1 m1 delivered r0 session_worker_1 | brief only", *merged]
    );

    // Owner notes: newest-first dedup, legacy serde default, item + byte-budget caps, adversarial bound.
    assert!(
        inputs(&json!({"tasks": [], "decisions": [], "missions": [], "escalations": []}))
            .owner_notes
            .is_empty()
    );
    assert!(inputs(&store_json(1)).owner_notes.is_empty());
    assert_eq!(
        inputs(&json!({"owner_notes": ["told once", "told twice"]})).owner_notes,
        ["told once", "told twice"]
    );

    let dedup = json!({"owner_notes": ["deploy ffc9fe7", "review task 5 and task 6", "deploy ffc9fe7", "resume residents flake and rsi", "review task 5 and task 6"]});
    let dv = CoordinatorView::of(&inputs(&dedup));
    assert!(
        dv.text.contains("Already told the owner (3 of 3):")
            && footer(&dv.text).contains("0 owner note(s)")
    );
    assert_eq!(
        owner_lines(&dv.text),
        [
            "deploy ffc9fe7",
            "review task 5 and task 6",
            "resume residents flake and rsi"
        ]
    );
    assert_eq!(CoordinatorView::of(&inputs(&dedup)), dv);

    let short = CoordinatorView::of(&inputs(
        &json!({"owner_notes": (0..14).map(|i| json!(format!("short note {i}"))).collect::<Vec<_>>()}),
    ));
    let sl = owner_lines(&short.text);
    assert!(short.text.contains(&format!(
        "Already told the owner ({OWNER_NOTES} of {OWNER_NOTES}):"
    )));
    assert!(
        footer(&short.text).contains("4 owner note(s)")
            && sl.len() == OWNER_NOTES
            && sl[0] == "short note 0"
            && sl[OWNER_NOTES - 1] == "short note 9"
    );

    let bulky = CoordinatorView::of(&inputs(
        &json!({"owner_notes": (0..12).map(|i| json!(format!("bulky note {i:02} {}", "a".repeat(180)))).collect::<Vec<_>>()}),
    ));
    let bl = owner_lines(&bulky.text);
    assert!(
        bl.len() == 3
            && bl[0].starts_with("bulky note 00")
            && bl[2].starts_with("bulky note 02")
            && footer(&bulky.text).contains("9 owner note(s)")
    );

    let mut adv = store_json(200);
    adv["owner_notes"] = json!(
        (0..OWNER_NOTES * 2 + 4)
            .map(|i| format!("owner note {i:02}: {}", "z".repeat(1100)))
            .collect::<Vec<_>>()
    );
    let av = CoordinatorView::of(&inputs(&adv));
    assert!(av.text.len() <= WAKE_CAP && av.text.lines().all(|l| l.len() <= 320));
    let al = owner_lines(&av.text);
    assert!(al.len() == 2 && al[0].len() == 320 && al[0].ends_with('…'));
    let rt: Value = serde_json::from_str(&serde_json::to_string(&adv).unwrap()).unwrap();
    assert_eq!(CoordinatorView::of(&inputs(&rt)), av);
}
