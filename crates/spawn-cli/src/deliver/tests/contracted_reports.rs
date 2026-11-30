#![cfg(test)]

//! A contracted task's report is its sealed handoff only: a finished prose
//! report, which a brief-only task's collection would take, never moves a
//! contracted task to reported (so its changes never reach a gate
//! unchecked against its contract); its worker is told once, and the
//! report is left where it is. A brief-only task's report is taken as it
//! always was.

use super::super::REPORT;
use super::stub::held;
use super::{Db, NOW, collect, delivered_task, note_sent};

const FINISHED: &str = "## Outcome\ndone\n## What changed\nweb/public/sw.js rewritten\n\
## Open issues\nnone\n";

#[test]
fn a_contracted_tasks_prose_report_is_never_taken_and_its_worker_is_told_once() {
    let db = Db::new("contracted_prose");
    let (mut task, mut facts, root) = delivered_task(&db, "contracted");
    task.contract = Some(held(task.id, None));
    let workspace = root.join(&task.agent_id);
    std::fs::write(workspace.join(REPORT), FINISHED).expect("a finished report");

    let lines = collect(&db, &task, &facts, &root);
    assert!(
        matches!(lines.as_slice(), [line] if line.contains("handoff not taken")),
        "{lines:?}"
    );
    assert_eq!(
        db.task(task.id),
        ("delivered".to_string(), None),
        "a contracted task stays delivered on prose alone"
    );
    assert!(db.records(task.id, "task.reported").is_empty());
    assert!(workspace.join(REPORT).is_file(), "the report stays");
    let notes = db.notes(&task.session_id);
    let [(_, key, text)] = notes.as_slice() else {
        panic!("one note: {notes:?}");
    };
    assert!(
        key.starts_with(&format!("handoff-refused-{}-", task.id)),
        "{key}"
    );
    assert!(
        text.contains(".spawn/handoff.json") && text.contains("this is not a new task"),
        "{text}"
    );

    // Told once: the same report again adds nothing.
    facts.dispatched = vec![note_sent(key, NOW - 1_000, None)];
    assert_eq!(collect(&db, &task, &facts, &root), Vec::<String>::new());
    assert_eq!(db.notes(&task.session_id).len(), 1);
    assert_eq!(db.task(task.id).0, "delivered");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_brief_only_tasks_finished_report_is_taken_as_before() {
    let db = Db::new("brief_only_prose");
    let (task, facts, root) = delivered_task(&db, "brief");
    assert!(task.contract.is_none());
    std::fs::write(root.join(&task.agent_id).join(REPORT), FINISHED).expect("a report");
    assert_eq!(
        collect(&db, &task, &facts, &root),
        [format!("deliver: task #{} reported", task.id)]
    );
    assert_eq!(db.task(task.id).0, "reported");
    let _ = std::fs::remove_dir_all(&root);
}
