#![cfg(test)]

use super::super::attempts::{delivered, reissues};
use super::super::news::news_items;
use super::super::rows::TaskRow;
use super::super::waits::DELIVERY_RETRIES;
use super::{failed_switch, pass, sent, task, work, worker};
use crate::dispatch::{Facts, Why};
use spawn_core::command::CommandAction;
use spawn_core::event::ModelProfile;
use spawn_core::mission::TaskState;

/// Audit #2, GitHub issue #3, objective 006: a model switch's Stop that
/// fails leaves the worker live on the wrong profile. The task stays
/// waiting; the Stop is sent again under a new key once due, though the
/// worker's judgement went stale with the Stop's own records (it changed
/// nothing on the worker); after the retries no Stop goes out, and the
/// supervisor hears, with the task named.
#[test]
fn a_failed_switch_stop_is_retried_under_a_new_key_then_escalated() {
    let cheap = TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "resident")
    };
    let work = work(vec![cheap]);
    let mut facts = worker(true, true);
    // The Stop's records are newer than the judgement.
    facts.evidence_seq = Some(8);
    facts.stops.push(failed_switch("switch-model-4-0", 1_000));
    facts.dispatched.push(sent(
        10,
        "switch-model-4-0",
        1_000,
        Some("kill-session refused"),
    ));

    let early = pass(&work, &facts, 1_000 + 59_999);
    assert!(early.orders.is_empty(), "{:?}", early.orders);
    assert!(
        early.pending.is_empty(),
        "a retry is coming: {:?}",
        early.pending
    );
    assert!(early.delivered.is_empty());
    let due = pass(&work, &facts, 1_000 + 60_000);
    assert_eq!(due.orders.len(), 1, "{:?}", due.orders);
    assert_eq!(due.orders[0].key, "stop-exec_3-retry-1");
    assert_eq!(due.orders[0].session_id, "session_resident_core");
    assert_eq!(due.orders[0].action, CommandAction::Stop {});
    assert_eq!(due.orders[0].task, None, "a stop delivers nothing");

    // Every retry fails: at most four Stops in all, then none.
    let mut at = 70_000;
    for retry in 1..=DELIVERY_RETRIES {
        facts
            .stops
            .push(failed_switch(&format!("stop-exec_3-retry-{retry}"), at));
        at += 2 * 3_600_000;
    }
    assert_eq!(facts.stops.len(), 4);
    let spent = pass(&work, &facts, at);
    assert!(spent.delivered.is_empty(), "never delivered");
    assert_eq!(spent.orders.len(), 1, "only the digest: {:?}", spent.orders);
    assert_eq!(spent.orders[0].session_id, "session_supervisor");
    let CommandAction::Input { text, tags } = &spent.orders[0].action else {
        panic!("a digest is typed input");
    };
    assert_eq!(tags, &["session_resident_core stop-exec_3"]);
    assert!(text.contains("task #4"), "{text}");
    assert!(text.contains("stop failed"), "{text}");
    assert_eq!(spent.pending[0].why, Why::StopFailed);

    // Told: nothing more, and the task still waits.
    let told = pass(&work, &facts, at + 3_600_000);
    assert!(
        told.orders
            .iter()
            .all(|order| order.session_id != "session_resident_core"),
        "{:?}",
        told.orders
    );
    // A fresh idle judgement does not plan the switch again either.
    facts.evidence_seq = Some(5);
    assert!(crate::deliver::orders(&work, &[facts], at).is_empty());
}

/// Before the fix the retry waited for the planned Stop's own key: the
/// same key every pass, deduplicated to the finished command, forever.
/// A switch Stop that succeeds still ends in the Resume that delivers.
#[test]
fn a_switch_stop_that_succeeds_leads_to_the_resume_that_delivers() {
    let cheap = TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "resident")
    };
    let work = work(vec![cheap]);
    let first = pass(&work, &worker(true, true), 0);
    assert_eq!(first.orders[0].key, "switch-model-4-0");
    // Stopped: no execution is live, so no stop is under way.
    let mut stopped = worker(false, false);
    stopped
        .dispatched
        .push(sent(10, "switch-model-4-0", 1_000, None));
    let resume = pass(&work, &stopped, 2_000);
    assert_eq!(resume.orders.len(), 1, "{:?}", resume.orders);
    assert_eq!(resume.orders[0].key, "deliver-4-0");
    assert_eq!(resume.orders[0].task, Some(4));
    assert!(matches!(
        resume.orders[0].action,
        CommandAction::Resume {
            model: Some(ModelProfile::Cheap),
            ..
        }
    ));
}

/// H1 and E: a delivery that failed typed nothing, so the task waits
/// and the delivery is planned again under a key of its own, with a
/// wait that doubles; once the retries are spent the supervisor hears.
#[test]
fn a_failed_delivery_waits_and_is_retried_then_escalated() {
    let tasks = work(vec![task(4, TaskState::Assigned, "resident")]);
    let mut facts = worker(true, true);
    facts
        .dispatched
        .push(sent(10, "deliver-4-0", 1_000, Some("terminal disappeared")));
    let rows = |facts: &Facts| vec![facts.clone()];
    assert!(delivered(&tasks, &rows(&facts)).is_empty(), "not delivered");
    assert!(
        news_items(&tasks, &rows(&facts)).is_empty(),
        "a retry is coming: no one is asked yet"
    );
    assert!(crate::deliver::orders(&tasks, &rows(&facts), 1_000 + 59_999).is_empty());
    let retry = crate::deliver::orders(&tasks, &rows(&facts), 1_000 + 60_000);
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].key, "deliver-4-0-retry-1");
    assert_eq!(retry[0].task, Some(4), "the retry delivers the task");
    assert!(matches!(retry[0].action, CommandAction::Input { .. }));

    // The wait doubles, and the retry fits what the worker is now.
    facts.dispatched.push(sent(
        11,
        "deliver-4-0-retry-1",
        70_000,
        Some("terminal disappeared"),
    ));
    let mut down = facts.clone();
    down.live = false;
    assert!(crate::deliver::orders(&tasks, &rows(&down), 70_000 + 119_999).is_empty());
    let retry = crate::deliver::orders(&tasks, &rows(&down), 70_000 + 120_000);
    assert_eq!(retry[0].key, "deliver-4-0-retry-2");
    assert!(matches!(retry[0].action, CommandAction::Resume { .. }));

    // A retry that succeeds delivers the task, by its own command.
    let mut landed = facts.clone();
    landed
        .dispatched
        .push(sent(12, "deliver-4-0-retry-2", 300_000, None));
    assert_eq!(delivered(&tasks, &rows(&landed)), vec![(4, 12)]);

    // Once the retries are spent nothing is sent. A first delivery is
    // re-issued, not escalated; a re-issue's is: a person is asked.
    for retry in 2..=DELIVERY_RETRIES {
        facts.dispatched.push(sent(
            20,
            &format!("deliver-4-0-retry-{retry}"),
            100_000,
            Some("terminal disappeared"),
        ));
    }
    assert!(crate::deliver::orders(&tasks, &rows(&facts), i64::MAX / 2).is_empty());
    assert!(news_items(&tasks, &rows(&facts)).is_empty(), "re-issued");
    let reissue = work(vec![TaskRow {
        reissue_of: Some(3),
        ..task(4, TaskState::Assigned, "resident")
    }]);
    assert!(crate::deliver::orders(&reissue, &rows(&facts), i64::MAX / 2).is_empty());
    assert!(reissues(&reissue, &rows(&facts), i64::MAX / 2).is_empty());
    let items = news_items(&reissue, &rows(&facts));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].why, Why::DeliveryFailed);
    assert_eq!(items[0].tag(), "session_resident_core deliver-4-0");
}
