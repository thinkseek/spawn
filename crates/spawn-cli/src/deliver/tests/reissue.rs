#![cfg(test)]

use super::super::attempts::{
    Attempts, delivered, delivery_of, delivery_spent, judge_attempts, reissues,
};
use super::super::news::news_items;
use super::super::orders::next_due;
use super::super::rows::{Attempt, Moved, TaskRow};
use super::super::status::delivery_status;
use super::super::unfinished_note::note_retry;
use super::super::waits::{
    DELIVERY_RETRIES, NOT_READY_FREE, NOT_READY_RETRY_MS, Waits, retry_wait_ms,
};
use super::super::work::Work;
use super::{note_sent, pass, sent, short_waits, task, with, worker};
use crate::dispatch::{Facts, Sent, Why};
use spawn_core::command::CommandAction;
use spawn_core::mission::TaskState;

// --- spent deliveries: re-issued, escalated, tried after a deploy -------

/// The host's refusal of task 66 on 2026-11-06, as the Bridge reports a
/// staging refused before typing to the dispatcher.
const REFUSED: &str = "pane state Ready does not accept input: submit text refused before \
                       typing (set-buffer failed: command too long)";

/// `facts` with the delivery `key` of a task refused before typing at
/// every attempt until spent: the ten free refusals, then four counted,
/// the last one finished at `last`.
fn spent_facts(key: &str, last: i64) -> Facts {
    let mut facts = worker(true, true);
    let total = NOT_READY_FREE + DELIVERY_RETRIES + 1;
    for n in 0..total {
        let attempt = if n == 0 {
            key.to_string()
        } else {
            format!("{key}-retry-{n}")
        };
        let at = last - i64::try_from(total - 1 - n).expect("small") * 1_000;
        let id = 100 + i64::try_from(n).expect("small");
        facts.dispatched.push(sent(id, &attempt, at, Some(REFUSED)));
    }
    facts
}

#[test]
fn the_waits_are_read_from_the_environment_with_their_defaults() {
    let (waits, warnings) = Waits::read(|_| None);
    assert_eq!(waits, Waits::default());
    assert_eq!(waits.retry_ms, 60_000);
    assert_eq!(waits.reissue_after_ms, 300_000);
    assert!(warnings.is_empty());
    let (waits, warnings) = Waits::read(|name| match name {
        "SPAWN_DELIVERY_RETRY_SECS" => Some("2".to_string()),
        "SPAWN_REISSUE_AFTER_SECS" => Some(" 10 ".to_string()),
        _ => None,
    });
    assert_eq!(waits, short_waits());
    assert!(warnings.is_empty());
    let (waits, warnings) =
        Waits::read(|name| (name == "SPAWN_REISSUE_AFTER_SECS").then(|| "soon".to_string()));
    assert_eq!(waits.reissue_after_ms, 300_000, "the default holds");
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("SPAWN_REISSUE_AFTER_SECS"),
        "{warnings:?}"
    );
}

/// The wait after a refusal for a pane not ready is
/// `SPAWN_DELIVERY_NOT_READY_MS`, in milliseconds, from 100; anything
/// else warns and keeps 5 s. It moves when the next try is due, never
/// how many refusals are free.
#[test]
fn the_not_ready_wait_is_read_in_milliseconds_from_its_floor() {
    let read = |value: &str| {
        let value = value.to_string();
        Waits::read(move |name| (name == "SPAWN_DELIVERY_NOT_READY_MS").then(|| value.clone()))
    };
    let (waits, warnings) = read("500");
    assert_eq!(waits.not_ready_ms, 500);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(read(" 100 ").0.not_ready_ms, 100, "the floor itself");
    for bad in ["99", "5", "0", "-500", "0.5", "soon"] {
        let (waits, warnings) = read(bad);
        assert_eq!(waits.not_ready_ms, 5_000, "{bad}: the default holds");
        assert_eq!(warnings.len(), 1, "{bad}");
        assert!(
            warnings[0].contains("SPAWN_DELIVERY_NOT_READY_MS")
                && warnings[0].contains("milliseconds from 100"),
            "{warnings:?}"
        );
    }
}

/// A delivery and a note refused for a pane not ready go again
/// `not_ready_ms` after, whatever it is set to; the refusals free of
/// count stay [`NOT_READY_FREE`].
#[test]
fn a_refusal_goes_again_after_the_not_ready_wait_it_is_given() {
    use spawn_core::bridge::PANE_NOT_READY;
    let waits = Waits {
        not_ready_ms: 500,
        ..Waits::default()
    };
    let refused = format!("pane state Busy {PANE_NOT_READY}");
    let first = sent(7, "deliver-3-0", 10_000, Some(&refused));
    assert!(matches!(
        judge_attempts(&waits, &[&first]),
        Attempts::Retry { due_ms: 10_500, .. }
    ));
    let key = "report-unfinished-7-0-00000000000000ab";
    let mut facts = worker(true, true);
    facts.dispatched = vec![note_sent(key, 1_000, Some(&refused))];
    assert_eq!(note_retry(key, &facts, &waits, 1_499), None);
    assert_eq!(
        note_retry(key, &facts, &waits, 1_500).as_deref(),
        Some("report-unfinished-7-0-00000000000000ab-retry-1")
    );
    // Spent after the same count as at 5 s.
    let mut all: Vec<Sent> = Vec::new();
    for n in 0..=NOT_READY_FREE {
        let attempt = if n == 0 {
            "deliver-3-0".to_string()
        } else {
            format!("deliver-3-0-retry-{n}")
        };
        let id = 100 + i64::try_from(n).expect("small");
        all.push(sent(id, &attempt, 10_000 + id, Some(&refused)));
    }
    // One past the free refusals: a counted retry, due by the counted
    // wait under either not-ready wait.
    let refs: Vec<&Sent> = all.iter().collect();
    let due = |waits: &Waits| match judge_attempts(waits, &refs) {
        Attempts::Retry { due_ms, .. } => due_ms,
        _ => panic!("one counted failure is retried"),
    };
    assert_eq!(due(&waits), due(&Waits::default()));
    assert_ne!(
        due(&waits),
        all.last().and_then(|s| s.finished_at_ms).expect("finished") + 500
    );
}

/// The first counted retry waits `SPAWN_DELIVERY_RETRY_SECS`, doubling.
#[test]
fn a_counted_retry_waits_the_set_retry_wait_doubling() {
    let tasks = with(vec![task(4, TaskState::Assigned, "resident")], None);
    let mut facts = worker(true, true);
    facts
        .dispatched
        .push(sent(10, "deliver-4-0", 1_000, Some("terminal disappeared")));
    assert!(crate::deliver::orders(&tasks, &[facts.clone()], 2_999).is_empty());
    assert_eq!(
        crate::deliver::orders(&tasks, &[facts.clone()], 3_000)[0].key,
        "deliver-4-0-retry-1"
    );
    facts.dispatched.push(sent(
        11,
        "deliver-4-0-retry-1",
        5_000,
        Some("terminal disappeared"),
    ));
    assert!(crate::deliver::orders(&tasks, &[facts.clone()], 8_999).is_empty());
    assert_eq!(
        crate::deliver::orders(&tasks, &[facts], 9_000)[0].key,
        "deliver-4-0-retry-2"
    );
}

/// Task 66: a first delivery refused before typing at every attempt is
/// not escalated; once `SPAWN_REISSUE_AFTER_SECS` have passed since its
/// last attempt, not before, it is re-issued with every attempt.
#[test]
fn a_spent_first_delivery_is_not_escalated_and_is_reissued_after_the_wait() {
    let tasks = with(vec![task(66, TaskState::Assigned, "resident")], None);
    let facts = spent_facts("deliver-66-0", 50_000);
    let rows = [facts];
    assert!(news_items(&tasks, &rows).is_empty(), "not for a person");
    assert!(
        crate::deliver::orders(&tasks, &rows, 59_999).is_empty(),
        "no retry"
    );
    assert!(reissues(&tasks, &rows, 50_000 + 9_999).is_empty());
    let due = reissues(&tasks, &rows, 50_000 + 10_000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].task, 66);
    let keys: Vec<&str> = due[0]
        .attempts
        .iter()
        .map(|attempt| attempt.key.as_str())
        .collect();
    assert_eq!(keys.len(), 14, "every attempt: {keys:?}");
    assert_eq!(keys[0], "deliver-66-0");
    assert_eq!(keys[13], "deliver-66-0-retry-13");
    assert_eq!(due[0].attempts[0].command, Some(100));
    assert_eq!(due[0].attempts[13].error.as_deref(), Some(REFUSED));
    assert!(
        crate::deliver::orders(&tasks, &rows, 50_000 + 10_000).is_empty(),
        "the re-issue, not a delivery"
    );
    // The stall layer hears it is given up: no stall either.
    let status = delivery_status(&tasks, &tasks.tasks[0], rows.first(), 55_000);
    assert!(status.given_up);
    assert!(status.line.contains("re-issued"), "{}", status.line);
    assert!(status.line.contains("in 5s"), "{}", status.line);
    // Through the whole pass, with an idle supervisor.
    let plan = pass(&tasks, &rows[0], 50_000 + 10_000);
    assert_eq!(plan.reissues, due);
    assert!(plan.pending.is_empty(), "{:?}", plan.pending);
}

/// One whose attempt may have typed the task is escalated and never
/// re-issued: the worker may have it.
#[test]
fn a_delivery_that_may_have_typed_is_escalated_and_not_reissued() {
    let tasks = with(vec![task(4, TaskState::Assigned, "resident")], None);
    let mut facts = spent_facts("deliver-4-0", 50_000);
    // An earlier attempt may have typed it, the later ones refused.
    facts.dispatched[3].error = Some(format!(
        "submit text: terminal host died; the text {}",
        spawn_core::bridge::MAY_HAVE_TYPED
    ));
    let rows = [facts];
    assert!(reissues(&tasks, &rows, i64::MAX / 2).is_empty());
    assert!(crate::deliver::orders(&tasks, &rows, i64::MAX / 2).is_empty());
    let items = news_items(&tasks, &rows);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].why, Why::DeliveryFailed);
    assert!(
        items[0].line.contains("may or may not"),
        "{}",
        items[0].line
    );
    let status = delivery_status(&tasks, &tasks.tasks[0], rows.first(), 60_000);
    assert!(!status.given_up, "its stall is escalated");
}

/// A re-issue whose delivery is spent too is escalated, naming the task
/// and the task it re-issued with the attempts of both, and never
/// re-issued again.
#[test]
fn a_spent_reissue_is_escalated_naming_both_tasks_and_not_reissued() {
    let before: Vec<Attempt> = (0..14)
        .map(|n| Attempt {
            command: Some(n),
            key: if n == 0 {
                "deliver-3-0".to_string()
            } else {
                format!("deliver-3-0-retry-{n}")
            },
            error: Some(REFUSED.to_string()),
        })
        .collect();
    let reissue = TaskRow {
        reissue_of: Some(3),
        reissued_attempts: Some(before),
        ..task(4, TaskState::Assigned, "resident")
    };
    let tasks = with(vec![reissue], None);
    let rows = [spent_facts("deliver-4-0", 50_000)];
    assert!(reissues(&tasks, &rows, i64::MAX / 2).is_empty());
    assert!(crate::deliver::orders(&tasks, &rows, i64::MAX / 2).is_empty());
    let items = news_items(&tasks, &rows);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].why, Why::DeliveryFailed);
    assert_eq!(items[0].tag(), "session_resident_core deliver-4-0");
    let line = &items[0].line;
    assert!(line.starts_with("task #4 (a re-issue of task #3) never reached its worker"));
    assert!(
        line.contains("`deliver-4-0` to `deliver-4-0-retry-13` (14 attempts)"),
        "{line}"
    );
    assert!(
        line.contains("`deliver-3-0` to `deliver-3-0-retry-13` (14 attempts)"),
        "{line}"
    );
    assert!(line.contains("command too long"), "{line}");
    assert!(!line.contains('\n'));
    let status = delivery_status(&tasks, &tasks.tasks[0], rows.first(), 60_000);
    assert!(status.given_up, "escalated as delivery failed: no stall");
}

/// After a `source.moved` record every spent delivery gets one attempt,
/// at once, keyed by the record's event id; none again for the same
/// record, none for a record from before it was spent. A success
/// delivers the task (its re-issue is then not made); a failure leaves
/// it as it was, until the next record.
#[test]
fn after_a_deploy_a_spent_delivery_is_tried_once_more_under_its_moved_key() {
    let reissue = TaskRow {
        reissue_of: Some(3),
        ..task(4, TaskState::Assigned, "resident")
    };
    let facts = spent_facts("deliver-4-0", 50_000);
    let moved = |id, at_ms| Some(Moved { id, at_ms });
    // A deploy before the delivery was spent gives it nothing.
    let early = with(vec![reissue.clone()], moved(70, 40_000));
    assert!(crate::deliver::orders(&early, std::slice::from_ref(&facts), 60_000).is_empty());
    // One after it: one attempt at once, delivering the task.
    let tasks = with(vec![reissue.clone()], moved(90, 60_000));
    let tried = crate::deliver::orders(&tasks, std::slice::from_ref(&facts), 60_001);
    assert_eq!(tried.len(), 1, "{tried:?}");
    assert_eq!(tried[0].key, "deliver-4-0-moved-90");
    assert_eq!(tried[0].task, Some(4));
    assert!(matches!(tried[0].action, CommandAction::Input { .. }));

    // In flight: nothing more, and no re-issue for a first delivery.
    let mut flying = facts.clone();
    flying.dispatched.push(Sent {
        succeeded: None,
        finished_at_ms: None,
        ..sent(200, "deliver-4-0-moved-90", 60_002, None)
    });
    assert!(crate::deliver::orders(&tasks, &[flying.clone()], 90_000).is_empty());
    let first = with(
        vec![task(4, TaskState::Assigned, "resident")],
        moved(90, 60_000),
    );
    assert!(reissues(&first, &[flying], i64::MAX / 2).is_empty());

    // Succeeded: the task is delivered by it; a pending re-issue is not made.
    let mut through = facts.clone();
    through
        .dispatched
        .push(sent(200, "deliver-4-0-moved-90", 62_000, None));
    assert_eq!(delivered(&first, &[through.clone()]), vec![(4, 200)]);
    assert!(reissues(&first, &[through], i64::MAX / 2).is_empty());

    // Failed: as it was. No attempt again for this record, no new
    // escalation; the re-issue of a first delivery still comes.
    let mut refused = facts.clone();
    refused
        .dispatched
        .push(sent(200, "deliver-4-0-moved-90", 62_000, Some(REFUSED)));
    assert!(crate::deliver::orders(&tasks, &[refused.clone()], i64::MAX / 2).is_empty());
    let items = news_items(&tasks, &[refused.clone()]);
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].tag(),
        "session_resident_core deliver-4-0",
        "the same item"
    );
    assert!(news_items(&first, &[refused.clone()]).is_empty());
    assert_eq!(reissues(&first, &[refused.clone()], 72_000).len(), 1);
    // The next deploy: one attempt more.
    let next = with(vec![reissue], moved(95, 63_000));
    assert_eq!(
        crate::deliver::orders(&next, &[refused], 63_001)[0].key,
        "deliver-4-0-moved-95"
    );

    // A spent revision's delivery gets its attempt too; one that may have
    // typed does not.
    let revision = with(
        vec![TaskRow {
            revisions: 1,
            ..task(5, TaskState::Revise, "resident")
        }],
        moved(90, 60_000),
    );
    assert_eq!(
        crate::deliver::orders(&revision, &[spent_facts("deliver-5-1", 50_000)], 60_001)[0].key,
        "deliver-5-1-moved-90"
    );
    let mut unsure = spent_facts("deliver-4-0", 50_000);
    unsure.dispatched[13].error = Some(spawn_core::bridge::MAY_HAVE_TYPED.to_string());
    assert!(crate::deliver::orders(&tasks, &[unsure], 60_001).is_empty());
}

/// The scorecard's view of a delivery spent before a deploy: the spend
/// counts (judged with any waits alike), and the deploy's extra attempt
/// is no part of the delivery.
#[test]
fn the_scorecard_counts_a_delivery_spent_before_a_deploy() {
    assert_eq!(delivery_of("deliver-4-0-moved-90"), None);
    assert_eq!(
        delivery_of("deliver-4-0-retry-13"),
        Some((4, "deliver-4-0"))
    );
    let facts = spent_facts("deliver-4-0", 50_000);
    let sent: Vec<&Sent> = facts.dispatched.iter().collect();
    assert!(delivery_spent(&sent));
    assert!(!delivery_spent(&sent[..13]), "one retry still due");
}

/// A deploy recorded while a first delivery waits for its re-issue: the
/// re-issue, once due, goes first, and no extra attempt beside it.
#[test]
fn a_due_reissue_takes_the_place_of_the_deploys_attempt() {
    let tasks = with(
        vec![task(4, TaskState::Assigned, "resident")],
        Some(Moved {
            id: 90,
            at_ms: 55_000,
        }),
    );
    let rows = [spent_facts("deliver-4-0", 50_000)];
    assert_eq!(
        crate::deliver::orders(&tasks, &rows, 55_001)[0].key,
        "deliver-4-0-moved-90",
        "before the re-issue is due"
    );
    assert!(crate::deliver::orders(&tasks, &rows, 60_000).is_empty());
    assert_eq!(reissues(&tasks, &rows, 60_000).len(), 1);
}

/// The timers the mission layer waits for are the waits its own rules
/// name: a delivery refused because the pane was not ready goes again
/// after [`NOT_READY_RETRY_MS`], one that failed after `retry_wait_ms` of
/// its failures, and neither is waited for once it is due (the step acts
/// on it then) or when its retries are spent.
#[test]
fn a_waiting_delivery_is_due_at_the_end_of_its_own_wait() {
    let mut refused = worker(true, true);
    refused.dispatched = vec![sent(
        30,
        "deliver-7-0",
        100_000,
        Some("pane state Busy does not accept input"),
    )];
    let tasks = Work {
        tasks: vec![task(7, TaskState::Assigned, "resident")],
        ..Work::default()
    };
    assert_eq!(
        next_due(&tasks, &[refused.clone()], 100_000),
        Some(100_000 + NOT_READY_RETRY_MS),
        "a refusal before typing waits the not-ready wait"
    );
    assert_eq!(
        next_due(&tasks, &[refused], 100_000 + NOT_READY_RETRY_MS),
        None,
        "a wait already over is the step's to act on now"
    );

    let mut failed = worker(true, true);
    failed.dispatched = vec![sent(31, "deliver-7-0", 500_000, Some("terminal gone"))];
    assert_eq!(
        next_due(&tasks, &[failed.clone()], 500_000),
        Some(500_000 + retry_wait_ms(1)),
        "a failed attempt waits its doubling wait"
    );
    failed.dispatched.push(sent(
        32,
        "deliver-7-0-retry-1",
        700_000,
        Some("terminal gone"),
    ));
    assert_eq!(
        next_due(&tasks, &[failed], 700_000),
        Some(700_000 + retry_wait_ms(2)),
        "each failure after the first waits twice as long"
    );
}

/// Nothing waits while nothing can be retried: an attempt in flight, one
/// that got through, a worker with a command in flight, and a delivery
/// the step is about to send for the first time.
#[test]
fn a_delivery_with_nothing_to_retry_waits_for_no_time() {
    let tasks = Work {
        tasks: vec![task(7, TaskState::Assigned, "resident")],
        ..Work::default()
    };
    let mut fresh = worker(true, true);
    fresh.dispatched = Vec::new();
    assert_eq!(next_due(&tasks, &[fresh.clone()], 0), None, "its first try");
    let mut through = worker(true, true);
    through.dispatched = vec![sent(30, "deliver-7-0", 100_000, None)];
    assert_eq!(
        next_due(&tasks, &[through], 100_000),
        None,
        "it got through"
    );
    let mut busy = worker(true, true);
    busy.command_state = crate::dispatch::DispatchCommandState::Open;
    busy.dispatched = vec![sent(
        31,
        "deliver-7-0",
        100_000,
        Some("pane state Busy does not accept input"),
    )];
    assert_eq!(
        next_due(&tasks, &[busy], 100_000),
        Some(100_000 + NOT_READY_RETRY_MS),
        "a command in flight holds the retry, but its end is an event: the wait is still \
         the one the attempt names"
    );
}
