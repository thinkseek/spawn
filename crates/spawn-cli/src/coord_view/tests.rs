//! The coordinator view: a 200-open-task fixture renders within the wake
//! cap, byte-identical across two folds, across the JSON the store hands a
//! restarted loop and across input order; the caps and left-out counts are
//! explicit; drifted and blocked tasks come first, and a rebase already
//! merged is neither shown nor urgent. Issue #423 adds the `Already told
//! the owner` section: the supervisor's last owner lines newest-first and
//! deduplicated, counted and bounded by the same 12 KiB cap under
//! adversarial oversized input.

use serde_json::{Value, json};
use spawn_core::coord::{Sha256, WAKE_CAP};

use super::{CoordinatorView, DECISIONS, MISSIONS, OWNER_NOTES, ViewInputs};

fn digest(label: &str) -> String {
    Sha256::of(label.as_bytes()).to_string()
}

/// The store's JSON for `tasks` open tasks, 40 decisions and 20 missions:
/// every task contracted with three leases, every third with a sealed
/// handoff, every fifth drifted, every seventh reported.
fn store_json(tasks: i64) -> Value {
    let tasks: Vec<Value> = (1..=tasks)
        .map(|id| {
            let handoff = (id % 3 == 0).then(|| {
                json!({"digest": digest(&format!("handoff {id}")),
                       "outcome": if id % 6 == 0 {
                           json!({"type": "blocked", "on": [{"type": "dependency", "task": id - 1}]})
                       } else {
                           json!({"type": "done"})
                       },
                       "open": []})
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
        .map(|n| {
            json!({"digest": digest(&format!("decision {n}")), "about": "mission",
                   "about_id": 1 + n % 4, "text": format!("Decision {n}: {}", "keep it small. ".repeat(20)),
                   "event": 1000 + n})
        })
        .collect();
    let missions: Vec<Value> = (1..=20)
        .map(|id| json!({"id": id, "state": "active", "text": "a mission ".repeat(40)}))
        .collect();
    json!({"tasks": tasks, "decisions": decisions, "missions": missions,
           "escalations": ["session_worker_3 stall-3-activity-1", "missions mission-9"]})
}

fn inputs(value: &Value) -> ViewInputs {
    serde_json::from_value(value.clone()).expect("the store's JSON reads")
}

#[test]
fn two_hundred_open_tasks_render_within_the_wake_cap_byte_identically() {
    let value = store_json(200);
    let first = CoordinatorView::of(&inputs(&value));
    assert!(
        first.text.len() <= WAKE_CAP,
        "{} bytes over the {WAKE_CAP}-byte cap",
        first.text.len()
    );
    // A second fold of the same records.
    let second = CoordinatorView::of(&inputs(&value));
    assert_eq!(first, second, "two folds, one view");
    // A loop killed and restarted reads the same rows back as JSON text.
    let restarted: Value =
        serde_json::from_str(&serde_json::to_string(&value).expect("writes")).expect("reads");
    assert_eq!(CoordinatorView::of(&inputs(&restarted)), first);
    // The store's order is not the view's: the view sorts by its own keys.
    let mut shuffled = value.clone();
    for key in ["tasks", "decisions", "missions", "escalations"] {
        shuffled[key].as_array_mut().expect("a list").reverse();
    }
    assert_eq!(CoordinatorView::of(&inputs(&shuffled)), first);
    assert_eq!(first.digest, Sha256::of(first.text.as_bytes()));
    assert_eq!(first.tag(), format!("context {}", first.digest));
}

#[test]
fn caps_and_left_out_counts_are_explicit() {
    let view = CoordinatorView::of(&inputs(&store_json(200)));
    let text = &view.text;
    assert!(text.starts_with("Spawn coordinator view, rebuilt from the log: 200 open task(s)"));
    let shown_decisions = text
        .lines()
        .filter(|line| line.contains(" mission:"))
        .count();
    assert!(shown_decisions <= DECISIONS, "{shown_decisions} decisions");
    let shown_missions = text
        .lines()
        .filter(|line| line.starts_with('#') && line.contains(" active: «"))
        .count();
    assert!(shown_missions <= MISSIONS, "{shown_missions} missions");
    let footer = text.lines().last().expect("a footer");
    assert!(footer.starts_with("Left out: "), "{footer}");
    assert!(!footer.starts_with("Left out: 0 task(s)"), "{footer}");
    assert!(
        footer.contains(&format!("{} mission(s)", 20 - shown_missions)),
        "{footer}"
    );
}

#[test]
fn drifted_and_blocked_tasks_come_first() {
    let view = CoordinatorView::of(&inputs(&store_json(200)));
    let tasks: Vec<&str> = view
        .text
        .lines()
        .skip_while(|line| !line.starts_with("Open tasks"))
        .skip(1)
        .take_while(|line| line.starts_with('#'))
        .collect();
    assert!(!tasks.is_empty());
    assert!(
        tasks[0].starts_with("#10 ") && tasks[0].ends_with("drift replan"),
        "{}",
        tasks[0]
    );
    let replans = tasks
        .iter()
        .take_while(|line| line.ends_with("drift replan"))
        .count();
    assert_eq!(replans, 20, "every replan is listed before any other task");
}

#[test]
fn a_small_fleet_is_shown_whole() {
    let view = CoordinatorView::of(&inputs(&store_json(3)));
    assert!(view.text.contains("Open tasks (3 of 3):"), "{}", view.text);
    assert!(
        view.text.contains("#3 waits on #2 (dependency)") || view.text.contains("handoff done")
    );
    assert!(
        view.text
            .contains("Left out: 0 task(s), 0 edge(s), 0 review(s), 0 escalation(s)")
    );
    let empty = CoordinatorView::of(&ViewInputs::default());
    assert!(empty.text.contains("0 open task(s)") && empty.text.len() < 1024);
}

#[test]
fn a_merged_rebase_is_no_longer_a_drift_to_answer() {
    let task = |id: i64, drift: Value| {
        json!({"id": id, "mission": 1, "state": "delivered",
               "session_id": format!("session_worker_{id}"), "drift": drift})
    };
    let value = json!({"tasks": [
        task(1, Value::Null),
        task(2, json!({"action": "rebase", "merged": true})),
        task(3, json!({"action": "rebase", "merged": false})),
        task(4, json!({"action": "replan", "merged": true})),
    ]});
    let read = inputs(&value);
    let pending: Vec<Option<&str>> = read
        .tasks
        .iter()
        .map(super::ViewTask::pending_drift)
        .collect();
    assert_eq!(pending, [None, None, Some("rebase"), Some("replan")]);
    let view = CoordinatorView::of(&read);
    let lines: Vec<&str> = view
        .text
        .lines()
        .skip_while(|line| !line.starts_with("Open tasks"))
        .skip(1)
        .take_while(|line| line.starts_with('#'))
        .collect();
    // A replan stands until a revision answers it, a merge or not; the
    // unmerged rebase comes next; the merged one sorts with the rest.
    assert!(
        lines[0].starts_with("#4 ") && lines[0].ends_with("drift replan"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("#3 ") && lines[1].ends_with("drift rebase"),
        "{lines:?}"
    );
    let merged = lines
        .iter()
        .find(|line| line.starts_with("#2 "))
        .expect("task 2");
    assert!(!merged.contains("drift"), "{merged}");
    assert_eq!(
        lines[2..],
        ["#1 m1 delivered r0 session_worker_1 | brief only", *merged]
    );
}

/// The body lines of the `Already told the owner` section, between its
/// heading and the footer.
fn owner_section_lines(text: &str) -> Vec<&str> {
    text.lines()
        .skip_while(|line| !line.starts_with("Already told the owner"))
        .skip(1)
        .take_while(|line| !line.starts_with("Left out:"))
        .collect()
}

/// The footer (the view's last line).
fn footer(text: &str) -> &str {
    text.lines().last().expect("a footer")
}

/// #423: the owner notes render as their own section in the order they
/// arrive (the attention extraction's newest-first), with duplicates
/// collapsed at their first position — never an alphabetical sort.
#[test]
fn owner_notes_render_newest_first_and_deduplicated() {
    let value = json!({
        "owner_notes": [
            "deploy ffc9fe7",
            "review task 5 and task 6",
            "deploy ffc9fe7",
            "resume residents flake and rsi",
            "review task 5 and task 6",
        ],
    });
    let view = CoordinatorView::of(&inputs(&value));
    assert!(
        view.text.contains("Already told the owner (3 of 3):"),
        "the deduped three are the section's lines: {}",
        view.text
    );
    assert_eq!(
        owner_section_lines(&view.text),
        [
            "deploy ffc9fe7",
            "review task 5 and task 6",
            "resume residents flake and rsi",
        ]
    );
    assert!(
        footer(&view.text).contains("0 owner note(s)"),
        "{}",
        footer(&view.text)
    );
    // Identical inputs fold to identical bytes and digest.
    assert_eq!(CoordinatorView::of(&inputs(&value)), view);
}

/// #423: more than N distinct notes, each far over the per-line bound,
/// combined with the full 200-task / 40-decision / 20-mission fixture,
/// still render inside the hard `WAKE_CAP` ceiling with every physical
/// line within `LINE` bytes, and fold byte-identically.
#[test]
fn adversarial_owner_notes_keep_the_wake_cap_and_line_bound() {
    let mut value = store_json(200);
    value["owner_notes"] = json!(
        (0..OWNER_NOTES * 2 + 4)
            .map(|i| format!("owner note {i:02}: {}", "z".repeat(1100)))
            .collect::<Vec<_>>()
    );
    let view = CoordinatorView::of(&inputs(&value));
    assert!(
        view.text.len() <= WAKE_CAP,
        "{} bytes over the {WAKE_CAP}-byte cap",
        view.text.len()
    );
    for line in view.text.lines() {
        assert!(line.len() <= 320, "a {}-byte line: {line}", line.len());
    }
    assert!(view.text.contains("Already told the owner"));
    // Every owner line is cut to exactly 320 bytes; the 800-byte section
    // (heading reservation 64) shows two such lines and stops.
    let owner_lines = owner_section_lines(&view.text);
    assert_eq!(owner_lines.len(), 2, "{owner_lines:?}");
    assert_eq!(owner_lines[0].len(), 320);
    assert!(owner_lines[0].ends_with('…'));
    // Determinism across folds and a JSON round trip.
    let restarted: Value =
        serde_json::from_str(&serde_json::to_string(&value).expect("writes")).expect("reads");
    assert_eq!(CoordinatorView::of(&inputs(&restarted)), view);
}

/// #423: the footer's `owner note(s)` count is the notes past the N item
/// cap plus the capped notes the byte budget could not show; the shown
/// lines are always the newest first.
#[test]
fn owner_notes_left_out_count_is_accurate() {
    // 14 short distinct notes in newest-first order: the N=10 item cap
    // leaves 4, and the 800-byte budget shows all ten capped lines.
    let value = json!({
        "owner_notes": (0..14)
            .map(|i| json!(format!("short note {i}")))
            .collect::<Vec<_>>(),
    });
    let view = CoordinatorView::of(&inputs(&value));
    assert!(
        view.text.contains(&format!(
            "Already told the owner ({OWNER_NOTES} of {OWNER_NOTES}):"
        )),
        "{}",
        view.text
    );
    assert!(
        footer(&view.text).contains("4 owner note(s)"),
        "{}",
        footer(&view.text)
    );
    let lines = owner_section_lines(&view.text);
    assert_eq!(lines.len(), OWNER_NOTES);
    assert_eq!(lines[0], "short note 0", "newest first");
    assert_eq!(
        lines[OWNER_NOTES - 1],
        "short note 9",
        "the cap keeps the newest ten"
    );

    // 12 distinct 194-byte notes: the budget (heading reservation 64 plus
    // 195 per line) shows the three newest (64 + 3*195 = 649; a fourth
    // would be 844 > 800). Seven of the capped ten are section-left and
    // two more are past the N cap: 9 left in total.
    let bulky: Vec<Value> = (0..12)
        .map(|i| json!(format!("bulky note {i:02} {}", "a".repeat(180))))
        .collect();
    let view = CoordinatorView::of(&inputs(&json!({"owner_notes": bulky})));
    let lines = owner_section_lines(&view.text);
    assert_eq!(
        lines.len(),
        3,
        "the budget shows the three newest: {lines:?}"
    );
    assert!(lines[0].starts_with("bulky note 00"), "{lines:?}");
    assert!(lines[2].starts_with("bulky note 02"), "{lines:?}");
    assert!(
        footer(&view.text).contains("9 owner note(s)"),
        "{}",
        footer(&view.text)
    );
}

/// #423: the store's `coordinator_view_inputs` JSON predates the owner
/// notes field (the postgres statement reads tables, not transcripts);
/// `#[serde(default)]` must keep that JSON deserializing, while JSON that
/// carries the field reads it.
#[test]
fn view_inputs_json_without_owner_notes_still_deserializes() {
    let legacy = json!({"tasks": [], "decisions": [], "missions": [], "escalations": []});
    let legacy_inputs = inputs(&legacy);
    assert!(legacy_inputs.owner_notes.is_empty());
    // The full store-shaped fixture (no owner_notes key) reads too.
    assert!(inputs(&store_json(1)).owner_notes.is_empty());
    let with_notes = json!({"owner_notes": ["told once", "told twice"]});
    assert_eq!(inputs(&with_notes).owner_notes, ["told once", "told twice"]);
    // A default view renders the empty owner section and the zero count.
    let empty = CoordinatorView::of(&ViewInputs::default());
    assert!(empty.text.contains("Already told the owner (0 of 0):"));
    assert!(footer(&empty.text).contains("0 owner note(s)"));
}

#[test]
fn coordinator_view_projects_live_dag_waves_and_critical_path() {
    let small = CoordinatorView::of(&inputs(&store_json(3)));
    assert!(
        small
            .text
            .contains("DAG: 1 wave(s), max width 3, critical path 1, 0 lease conflict(s)"),
        "{}",
        small.text
    );
    let larger = CoordinatorView::of(&inputs(&store_json(6)));
    assert!(
        larger
            .text
            .contains("DAG: 2 wave(s), max width 5, critical path 2, 0 lease conflict(s)"),
        "{}",
        larger.text
    );
}
