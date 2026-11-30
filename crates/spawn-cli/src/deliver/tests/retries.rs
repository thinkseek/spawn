#![cfg(test)]

use super::super::attempts::{delivered, reissues};
use super::super::news::news_items;
use super::super::reports::{delivery_mark, mark_delivery};
use super::super::rows::TaskRow;
use super::super::waits::{DELIVERY_RETRIES, NOT_READY_FREE, Waits};
use super::{bare, marked_workspace, sent, task, work, worker};
use crate::dispatch::{Order, Why};
use spawn_core::command::CommandAction;
use spawn_core::mission::TaskState;
use spawn_core::observation::SemanticState;

/// The live sequence of task 25: the worker's turn on task 24 ended,
/// task 25 was typed in at that instant and refused (the pane still
/// showed the turn: `pane state Busy does not accept input`), and then
/// the model judge read the idle worker's report on task 24, which asked
/// a question, as BLOCKED. The retry must still go out: the refused
/// delivery told the worker nothing, so its last delivery is task 24's,
/// which is closed, and a stopped turn is enough.
#[test]
fn a_delivery_refused_by_a_busy_pane_is_retried_to_a_blocked_worker_at_its_prompt() {
    let tasks = work(vec![
        task(24, TaskState::Accepted, "resident"),
        task(25, TaskState::Assigned, "resident"),
    ]);
    let mut facts = worker(true, true);
    if let Some(observation) = facts.observation.as_mut() {
        observation.state = SemanticState::Blocked;
    }
    facts.dispatched = vec![
        sent(30, "deliver-24-0", 500, None),
        sent(
            31,
            "deliver-25-0",
            1_000,
            Some("pane state Busy does not accept input"),
        ),
    ];
    // What `dispatch_facts` names now: the refused delivery is not the
    // worker's.
    facts.last_delivery = Some("deliver-24-0".to_string());
    let rows = vec![facts.clone()];
    assert!(delivered(&tasks, &rows).is_empty(), "task 25 never arrived");
    assert!(
        news_items(&tasks, &rows).is_empty(),
        "a retry is coming: no one is asked"
    );
    assert!(crate::deliver::orders(&tasks, &rows, 1_000 + 4_999).is_empty());
    let retry = crate::deliver::orders(&tasks, &rows, 1_000 + 5_000);
    assert_eq!(retry.len(), 1, "the retry goes out: {retry:?}");
    assert_eq!(retry[0].key, "deliver-25-0-retry-1");
    assert_eq!(retry[0].task, Some(25));
    let CommandAction::Input { text, .. } = &retry[0].action else {
        panic!("typed into the live worker");
    };
    assert!(text.contains("New task #25"), "{text}");

    // As the facts named it before the fix: the refused delivery as the
    // worker's last, so task 25 itself was "the open task it asked
    // about", and the BLOCKED worker never got its retry.
    let mut before = facts.clone();
    before.last_delivery = Some("deliver-25-0".to_string());
    assert!(crate::deliver::orders(&tasks, &[before], 1_000 + 600_000).is_empty());

    // The retry succeeds: task 25 is delivered by it.
    facts
        .dispatched
        .push(sent(32, "deliver-25-0-retry-1", 6_500, None));
    assert_eq!(delivered(&tasks, &[facts]), vec![(25, 32)]);
}

/// A pane not ready refuses before anything is typed: tried again soon,
/// without spending the retries a real failure gets, and escalated only
/// once refusals keep coming.
#[test]
fn a_pane_not_ready_is_not_a_failed_attempt() {
    let tasks = work(vec![task(4, TaskState::Assigned, "resident")]);
    let busy = "pane state Busy does not accept input";
    let mut facts = worker(true, true);
    let waits = Waits::default();
    let mut at = 1_000;
    for n in 0..5 {
        let key = if n == 0 {
            "deliver-4-0".to_string()
        } else {
            format!("deliver-4-0-retry-{n}")
        };
        facts.dispatched.push(sent(10 + n, &key, at, Some(busy)));
        let wait = waits.not_ready_wait_ms(usize::try_from(n + 1).expect("n"));
        assert!(
            crate::deliver::orders(&tasks, &[facts.clone()], at + wait - 1).is_empty(),
            "refusal {n} holds before {wait} ms"
        );
        let retry = crate::deliver::orders(&tasks, &[facts.clone()], at + wait);
        assert_eq!(retry.len(), 1, "refusal {n} is retried after {wait} ms");
        assert_eq!(retry[0].key, format!("deliver-4-0-retry-{}", n + 1));
        at += wait + 1_000;
    }
    // A real failure after them is the first failed attempt: one minute.
    facts.dispatched.push(sent(
        20,
        "deliver-4-0-retry-5",
        at,
        Some("terminal disappeared"),
    ));
    assert!(crate::deliver::orders(&tasks, &[facts.clone()], at + 59_999).is_empty());
    assert_eq!(
        crate::deliver::orders(&tasks, &[facts.clone()], at + 60_000)[0].key,
        "deliver-4-0-retry-6"
    );

    // Refusals without end count once past the free ones: spent, and
    // escalated (a revision's delivery is never re-issued).
    let mut stuck = worker(true, true);
    for n in 0..=(NOT_READY_FREE + DELIVERY_RETRIES) {
        let key = if n == 0 {
            "deliver-4-1".to_string()
        } else {
            format!("deliver-4-1-retry-{n}")
        };
        stuck.dispatched.push(sent(40, &key, 1_000, Some(busy)));
    }
    let revision = work(vec![TaskRow {
        revisions: 1,
        ..task(4, TaskState::Revise, "resident")
    }]);
    assert!(crate::deliver::orders(&revision, &[stuck.clone()], i64::MAX / 2).is_empty());
    assert!(reissues(&revision, &[stuck.clone()], i64::MAX / 2).is_empty());
    let items = news_items(&revision, &[stuck]);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].why, Why::DeliveryFailed);
}

/// A delivery that may have typed the task is not sent again: the
/// supervisor is asked at once.
#[test]
fn a_delivery_that_may_have_typed_is_escalated_not_retried() {
    let tasks = work(vec![task(4, TaskState::Assigned, "resident")]);
    let mut facts = worker(true, true);
    facts.dispatched.push(sent(
        10,
        "deliver-4-0",
        1_000,
        Some(&format!("the text {}", spawn_core::bridge::MAY_HAVE_TYPED)),
    ));
    let rows = vec![facts];
    assert!(crate::deliver::orders(&tasks, &rows, i64::MAX / 2).is_empty());
    let items = news_items(&tasks, &rows);
    assert_eq!(items[0].why, Why::DeliveryFailed);
    assert!(
        items[0].line.contains("may or may not"),
        "{}",
        items[0].line
    );
}

/// A retry keeps the delivery's first mark, which decides which report
/// is new.
#[test]
fn a_retry_keeps_the_deliverys_mark() {
    let (root, workspace, order) = marked_workspace("retry");
    let mark = workspace.join(delivery_mark(&order.key).as_path());
    let first = std::fs::metadata(&mark).and_then(|meta| meta.modified());
    let retry = Order {
        key: format!("{}-retry-1", order.key),
        ..order
    };
    mark_delivery(&bare(&root), &retry).expect("mark");
    assert!(!workspace.join(delivery_mark(&retry.key).as_path()).exists());
    assert_eq!(
        std::fs::metadata(&mark)
            .and_then(|meta| meta.modified())
            .ok(),
        first.ok()
    );
    let _ = std::fs::remove_dir_all(&root);
}
