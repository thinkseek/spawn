#![cfg(test)]

use super::super::REPORT;
use super::{Db, NOW, collect, delivered_task, note_sent, worker};
use serde_json::json;

#[test]
fn a_note_refused_untyped_goes_again_after_its_wait_and_one_that_reached_does_not() {
    use super::super::unfinished_note::note_retry;
    use super::super::waits::{NOT_READY_FREE, NOT_READY_RETRY_MS, Waits};
    use spawn_core::bridge::{MAY_HAVE_TYPED, PANE_NOT_READY};
    let key = "report-unfinished-7-0-00000000000000ab";
    let mut facts = worker(true, true);
    assert_eq!(
        note_retry(key, &facts, &Waits::default(), 0),
        None,
        "never sent: nothing to retry"
    );
    let refused = format!("pane state Busy {PANE_NOT_READY}");
    facts.dispatched = vec![note_sent(key, 1_000, Some(&refused))];
    assert_eq!(
        note_retry(
            key,
            &facts,
            &Waits::default(),
            1_000 + NOT_READY_RETRY_MS - 1
        ),
        None,
        "its wait has not passed"
    );
    assert_eq!(
        note_retry(key, &facts, &Waits::default(), 1_000 + NOT_READY_RETRY_MS).as_deref(),
        Some("report-unfinished-7-0-00000000000000ab-retry-1")
    );
    facts.dispatched = vec![note_sent(key, 1_000, None)];
    assert_eq!(
        note_retry(key, &facts, &Waits::default(), i64::MAX / 2),
        None,
        "typed: told once"
    );
    let maybe = format!("the text {MAY_HAVE_TYPED}");
    facts.dispatched = vec![note_sent(key, 1_000, Some(&maybe))];
    assert_eq!(
        note_retry(key, &facts, &Waits::default(), i64::MAX / 2),
        None,
        "may have been typed"
    );
    facts.dispatched = (0..=NOT_READY_FREE)
        .map(|n| {
            let attempt = if n == 0 {
                key.to_string()
            } else {
                format!("{key}-retry-{n}")
            };
            note_sent(&attempt, 1_000, Some(&refused))
        })
        .collect();
    assert_eq!(
        note_retry(key, &facts, &Waits::default(), i64::MAX / 2),
        None,
        "its tries are spent"
    );
    facts.dispatched = vec![note_sent(
        "report-unfinished-7-0-ffffffffffffffff",
        1_000,
        Some(&refused),
    )];
    assert_eq!(
        note_retry(key, &facts, &Waits::default(), i64::MAX / 2),
        None,
        "another content's note"
    );
}

/// Task 124's report (2026-11-07), written as a template before its
/// validation ended.
const TEMPLATE: &str = "## Outcome\n\ndone: the slice 10 owner contract is written.\n\n\
## What changed\n\nOne change set.\n\n**Results.** PENDING_RESULTS\n\n## Open issues\n\n\
PENDING_ISSUES\n";

#[test]
fn a_template_report_is_not_taken_and_its_worker_is_told_once() {
    let db = Db::new("unfinished_once");
    let (task, mut facts, root) = delivered_task(&db, "template");
    let report = root.join(&task.agent_id).join(REPORT);
    std::fs::write(&report, TEMPLATE).expect("report");

    let lines = collect(&db, &task, &facts, &root);
    assert!(
        matches!(lines.as_slice(), [line] if line.contains(&format!("task #{} report not taken, unfinished", task.id))),
        "{lines:?}"
    );
    assert_eq!(
        db.task(task.id),
        ("delivered".to_string(), None),
        "not taken"
    );
    assert!(
        report.is_file(),
        "the draft stays where the worker wrote it"
    );
    let notes = db.notes(&task.session_id);
    let [(command, key, text)] = notes.as_slice() else {
        panic!("one note: {notes:?}");
    };
    assert!(
        key.starts_with(&format!("report-unfinished-{}-0-", task.id)),
        "{key}"
    );
    for words in [
        "Your report is not finished: line 9: the placeholder PENDING_RESULTS («**Results.** \
         PENDING_RESULTS»); line 13: the placeholder PENDING_ISSUES («PENDING_ISSUES»); write \
         `.spawn/report.md` once, when everything is done",
        &format!(
            "[Your report on task #{} was not taken — this is not a new task]",
            task.id
        ),
    ] {
        assert!(text.contains(words), "{words:?} in {text}");
    }
    let records = db.records(task.id, "task.report_unfinished");
    let [record] = records.as_slice() else {
        panic!("one record of the check: {records:?}");
    };
    assert_eq!(record["revision"], 0);
    assert_eq!(record["note"], key.as_str());
    assert_eq!(record["command_id"], *command);
    assert_eq!(
        record["markers"],
        json!([
            {"line": 9, "kind": "placeholder", "marker": "PENDING_RESULTS",
             "text": "**Results.** PENDING_RESULTS"},
            {"line": 13, "kind": "placeholder", "marker": "PENDING_ISSUES",
             "text": "PENDING_ISSUES"},
        ])
    );

    // The note was typed, and the worker stopped again with the same file.
    facts.dispatched = vec![note_sent(key, NOW - 1_000, None)];
    assert_eq!(collect(&db, &task, &facts, &root), Vec::<String>::new());
    // Facts that no longer hold the note (it is more than a day old).
    facts.dispatched.clear();
    assert_eq!(collect(&db, &task, &facts, &root), Vec::<String>::new());
    assert_eq!(db.notes(&task.session_id).len(), 1, "told once");
    assert_eq!(db.records(task.id, "task.report_unfinished").len(), 1);
    assert_eq!(db.task(task.id).0, "delivered");
    let _ = std::fs::remove_dir_all(&root);
}

/// Objective 171: a worker's report holding a token and a PGPASSWORD=
/// value, taken by the deliver loop's route (no command writes a
/// report), is stored masked in `task.reported` and the task's row.
#[test]
fn a_reports_credentials_are_stored_masked() {
    let token = "ghp_171madeup0123456789abcdefghijklmnopq";
    let password = "hunter171hunter171";
    let db = Db::new("report_masked");
    let (task, facts, root) = delivered_task(&db, "masked");
    std::fs::write(
        root.join(&task.agent_id).join(REPORT),
        format!(
            "## Outcome\ndone; the deploy log said: curl -H 'Authorization: Bearer {token}' \
             and PGPASSWORD={password} psql\n## What changed\nnothing\n## Open issues\nnone\n"
        ),
    )
    .expect("report");
    let lines = collect(&db, &task, &facts, &root);
    let _ = std::fs::remove_dir_all(&root);
    let (state, report) = db.task(task.id);
    assert_eq!(state, "reported", "{lines:?}");
    let records = db.records(task.id, "task.reported");
    let [record] = records.as_slice() else {
        panic!("one task.reported: {records:?}");
    };
    let recorded = record["report"].as_str().expect("the record's report");
    for text in [recorded, report.as_deref().expect("the task's report")] {
        assert!(text.contains("[redacted]"), "{text}");
        assert!(!text.contains(token) && !text.contains(password), "{text}");
        assert!(text.contains("## What changed"), "{text}");
    }
}

#[test]
fn the_same_file_unchanged_is_not_told_again_and_a_new_draft_is() {
    let db = Db::new("unfinished_same");
    let (task, mut facts, root) = delivered_task(&db, "same");
    let report = root.join(&task.agent_id).join(REPORT);
    std::fs::write(&report, TEMPLATE).expect("report");
    collect(&db, &task, &facts, &root);
    let first = db.notes(&task.session_id);
    assert_eq!(first.len(), 1);
    facts.dispatched = vec![note_sent(&first[0].1, NOW - 1_000, None)];

    // Written again with the same content: the same file.
    std::fs::write(&report, TEMPLATE).expect("the same report again");
    assert_eq!(collect(&db, &task, &facts, &root), Vec::<String>::new());
    assert_eq!(db.notes(&task.session_id), first, "not told again");

    // Another draft: its own note, naming its own markers.
    std::fs::write(
        &report,
        "## Outcome\nIn progress (draft)\n\n## What changed\n- x.rs\n\n### Results\n(pending)\n",
    )
    .expect("another draft");
    let lines = collect(&db, &task, &facts, &root);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let notes = db.notes(&task.session_id);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_ne!(notes[0].1, notes[1].1, "one key per content");
    assert!(
        notes[1].2.contains(
            "line 2: the Outcome says it is a draft or in progress («In progress (draft)»); \
             line 8: «(pending)» is only (pending)"
        ),
        "{}",
        notes[1].2
    );
    assert_eq!(db.records(task.id, "task.report_unfinished").len(), 2);
    assert_eq!(db.task(task.id).0, "delivered");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_finished_report_is_taken() {
    let db = Db::new("unfinished_finished");
    let (task, mut facts, root) = delivered_task(&db, "finished");
    let workspace = root.join(&task.agent_id);
    std::fs::write(workspace.join(REPORT), TEMPLATE).expect("the draft");
    collect(&db, &task, &facts, &root);
    let note = db.notes(&task.session_id)[0].1.clone();
    facts.dispatched = vec![note_sent(&note, NOW - 1_000, None)];

    let finished = TEMPLATE
        .replace("PENDING_RESULTS", "cargo test: 812 passed.")
        .replace("PENDING_ISSUES", "none");
    std::fs::write(workspace.join(REPORT), &finished).expect("the report");
    let lines = collect(&db, &task, &facts, &root);
    assert_eq!(lines, [format!("deliver: task #{} reported", task.id)]);
    assert_eq!(
        db.task(task.id),
        ("reported".to_string(), Some(finished.trim().to_string()))
    );
    let reported = db.records(task.id, "task.reported");
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0]["commit"], "c1");
    assert!(!workspace.join(REPORT).exists(), "moved aside");
    assert!(
        workspace
            .join(format!(".spawn/reports/task-{}.md", task.id))
            .is_file()
    );
    assert_eq!(
        db.notes(&task.session_id).len(),
        1,
        "a finished report adds no note"
    );
    let _ = std::fs::remove_dir_all(&root);
}
