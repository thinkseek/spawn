#![cfg(test)]

use super::super::cancel::{cancel_notice, notice_task};
use super::super::rows::reassign_stop_key;
use super::super::waits::{RETRY_MAX_MS, retry_wait_ms};
use super::super::work::Work;
use super::{cancelled, failed_switch, orders, sent, task, work, worker};
use crate::dispatch::{Facts, Sent};
use spawn_core::command::CommandAction;
use spawn_core::mission::TaskState;

/// Task 7 cancelled while delivered, task 8 waiting for the same worker.
fn after_cancel(told: bool) -> Work {
    Work {
        tasks: vec![task(8, TaskState::Assigned, "resident")],
        cancelled: vec![cancelled(told)],
        ..Work::default()
    }
}

/// The worker in the middle of a turn.
fn working() -> Facts {
    let mut facts = worker(true, false);
    facts.last_delivery = Some("deliver-7-0".to_string());
    facts
}

/// The worker after its execution ended.
fn stopped() -> Facts {
    let mut facts = worker(false, false);
    facts.last_delivery = Some("deliver-7-0".to_string());
    facts
}

/// Objective 012: a resident in the middle of a turn whose latest task
/// was cancelled is stopped at once (the Stop takes its final
/// checkpoint), once per execution; its waiting task gets nothing. An
/// idle one is stopped the same way: no turn is interrupted, and its
/// notice comes with the resume.
#[test]
fn a_resident_working_on_a_cancelled_task_is_stopped_and_its_next_task_waits() {
    for facts in [working(), worker(true, true)] {
        let plan = orders(&after_cancel(false), &[facts]);
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0].key, "cancel-stop-7-exec_3");
        assert_eq!(plan[0].action, CommandAction::Stop {});
        assert_eq!(plan[0].task, None, "the stop carries no task");
    }
}

/// Once it has stopped, the resident is resumed with the notice, which
/// names the task and says it is cancelled; the waiting task is held
/// until the notice succeeded, then typed in as usual.
#[test]
fn a_stopped_resident_is_told_before_its_waiting_task_which_waits_for_the_notice() {
    let plan = orders(&after_cancel(false), &[stopped()]);
    assert_eq!(plan.len(), 1, "only the notice: {plan:?}");
    assert_eq!(plan[0].key, "cancel-notice-7-0");
    assert_eq!(notice_task(&plan[0].key), Some(7));
    let CommandAction::Resume {
        prompt: Some(text),
        model: None,
    } = &plan[0].action
    else {
        panic!("a resume that carries the notice: {:?}", plan[0].action);
    };
    assert!(
        text.contains("Task #7 of mission #1 was cancelled"),
        "{text}"
    );
    assert!(text.contains("do not write a report"), "{text}");
    assert!(
        !text.contains("brief 7"),
        "the notice does not repeat the brief"
    );

    // The notice is under way, then failed: the waiting task still waits.
    let mut sending = stopped();
    sending.command_state = crate::dispatch::DispatchCommandState::Open;
    assert!(orders(&after_cancel(false), &[sending]).is_empty());
    let mut resumed = worker(true, true);
    resumed.dispatched.push(Sent {
        succeeded: None,
        finished_at_ms: None,
        ..sent(30, "cancel-notice-7-0", 1_000, None)
    });
    assert!(
        orders(&after_cancel(false), &[resumed]).is_empty(),
        "a live worker whose notice is open is neither stopped nor given the task"
    );
    let mut failed = stopped();
    failed
        .dispatched
        .push(sent(30, "cancel-notice-7-0", 1_000, Some("pane not ready")));
    assert!(crate::deliver::orders(&after_cancel(false), &[failed.clone()], 1_001).is_empty());
    let retry = crate::deliver::orders(&after_cancel(false), &[failed], 1_000 + 60_000);
    assert_eq!(retry.len(), 1);
    assert_eq!(
        retry[0].key, "cancel-notice-7-1",
        "a retry under a key of its own"
    );
    // Only the latest of four failed notices still among the facts: the
    // retry is numbered after it, not by the count seen (which would
    // reuse `cancel-notice-7-1`, refused as a duplicate: nothing sent).
    let mut later = stopped();
    later
        .dispatched
        .push(sent(33, "cancel-notice-7-3", 1_000, Some("pane not ready")));
    let retry = crate::deliver::orders(&after_cancel(false), &[later], 1_000 + RETRY_MAX_MS);
    assert_eq!(retry.len(), 1, "{retry:?}");
    assert_eq!(retry[0].key, "cancel-notice-7-4", "a key never used");

    // Told: the waiting task goes to the idle worker.
    let plan = orders(&after_cancel(true), &[worker(true, true)]);
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_eq!(plan[0].task, Some(8));
    assert!(matches!(plan[0].action, CommandAction::Input { .. }));
}

/// Once the notice command is recorded (`told`), its failed outcome or
/// a dispatcher restart does not hold back an idle pane. An open command
/// still excludes concurrent input, and no pass adds another notice.
#[test]
fn a_recorded_cancel_notice_does_not_block_an_idle_pane() {
    for state in [TaskState::Assigned, TaskState::Revise] {
        for restart in [false, true] {
            let work = Work {
                tasks: vec![task(8, state, "resident")],
                cancelled: vec![cancelled(true)],
                ..Work::default()
            };
            let mut facts = worker(true, true);
            facts.last_delivery = Some("deliver-7-0".to_string());
            if !restart {
                facts
                    .dispatched
                    .push(sent(30, "cancel-notice-7-0", 1_000, Some("pane not ready")));
            }
            let plan = orders(&work, &[facts]);
            assert_eq!(
                plan.len(),
                1,
                "state={state:?}, restart={restart}: {plan:?}"
            );
            assert_eq!(plan[0].task, Some(8), "{plan:?}");
            assert!(
                matches!(plan[0].action, CommandAction::Input { .. }),
                "{plan:?}"
            );
            assert!(!plan[0].key.starts_with("cancel-"), "{plan:?}");
        }
    }
    let mut open = worker(true, true);
    open.command_state = crate::dispatch::DispatchCommandState::Open;
    open.dispatched.push(Sent {
        succeeded: None,
        finished_at_ms: None,
        ..sent(30, "cancel-notice-7-0", 1_000, None)
    });
    assert!(orders(&after_cancel(true), &[open]).is_empty());
}

/// GitHub #76: a resident stopped once for its cancelled task and
/// resumed since (by the recovery, which now takes a cancel's stop as an
/// interrupt) is not stopped again: the notice is typed into the live
/// session, under the first notice key. A stop that failed stopped
/// nothing, and is not "stopped for the task". A reassign's stop counts
/// as the task's stop too.
#[test]
fn a_live_resident_already_stopped_for_its_cancelled_task_gets_the_notice_not_another_stop() {
    let mut busy = working();
    busy.execution_id = Some("exec_5".to_string());
    busy.dispatched
        .push(sent(20, "cancel-stop-7-exec_3", 1_000, None));
    assert!(
        orders(&after_cancel(false), &[busy]).is_empty(),
        "mid-turn: neither stopped again nor typed into, until its prompt"
    );
    {
        let mut resumed = worker(true, true);
        resumed.execution_id = Some("exec_5".to_string());
        resumed
            .dispatched
            .push(sent(20, "cancel-stop-7-exec_3", 1_000, None));
        let plan = orders(&after_cancel(false), &[resumed]);
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0].key, "cancel-notice-7-0", "{plan:?}");
        assert_eq!(notice_task(&plan[0].key), Some(7));
        let CommandAction::Input { text, tags } = &plan[0].action else {
            panic!("the notice typed in, not a stop: {:?}", plan[0].action);
        };
        assert!(tags.is_empty());
        assert!(
            text.contains("Task #7 of mission #1 was cancelled"),
            "{text}"
        );
    }

    // Another task's stop, or this task's stop that failed: stopped now.
    for stop in [
        sent(20, "cancel-stop-70-exec_3", 1_000, None),
        sent(
            20,
            "cancel-stop-7-exec_2",
            1_000,
            Some("kill-session refused"),
        ),
    ] {
        let mut facts = worker(true, true);
        facts.dispatched.push(stop);
        let plan = orders(&after_cancel(false), &[facts]);
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0].key, "cancel-stop-7-exec_3");
        assert_eq!(plan[0].action, CommandAction::Stop {});
    }

    // A reassigned task: its reassign stop is the task's stop.
    let mut moved = cancelled(false);
    moved.reassigned_as = Some(9);
    moved.reassigned_to_session = Some("session_other".to_string());
    let reassigned = Work {
        cancelled: vec![moved],
        ..Work::default()
    };
    let plan = orders(&reassigned, &[worker(true, true)]);
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_eq!(plan[0].key, reassign_stop_key(7));
    assert_eq!(plan[0].action, CommandAction::Stop {});
    let mut resumed = worker(true, true);
    resumed
        .dispatched
        .push(sent(20, &reassign_stop_key(7), 1_000, None));
    let plan = orders(&reassigned, &[resumed]);
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_eq!(plan[0].key, "cancel-notice-7-0");
    assert!(matches!(plan[0].action, CommandAction::Input { .. }));
}

/// A cancel stop that failed and was reached by the dispatcher's retry
/// of it (`stop-<execution>-retry-<n>`, `dispatch::stops`) stopped the
/// worker for the task: once something resumed it, it gets the notice,
/// not a second round of stops. A retry that failed too, or a retry of a
/// Stop into an execution the task's stop never went to (someone
/// else's stop), stopped nothing for the task.
#[test]
fn a_cancel_stop_reached_by_its_retry_counts_as_stopped_for_the_task() {
    let refused = Some("kill-session refused");
    let resumed = |dispatched: Vec<Sent>| {
        let mut facts = worker(true, true);
        facts.execution_id = Some("exec_5".to_string());
        facts.dispatched = dispatched;
        facts
    };
    let recovered = resumed(vec![
        sent(20, "cancel-stop-7-exec_3", 1_000, refused),
        sent(21, "stop-exec_3-retry-1", 70_000, refused),
        sent(22, "stop-exec_3-retry-2", 200_000, None),
    ]);
    let plan = orders(&after_cancel(false), &[recovered]);
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_eq!(plan[0].key, "cancel-notice-7-0", "{plan:?}");
    assert!(matches!(plan[0].action, CommandAction::Input { .. }));

    for dispatched in [
        // Its retries failed as well: nothing reached the worker.
        vec![
            sent(20, "cancel-stop-7-exec_3", 1_000, refused),
            sent(21, "stop-exec_3-retry-1", 70_000, refused),
        ],
        // A retry of a Stop into another execution than the task's.
        vec![
            sent(20, "cancel-stop-7-exec_3", 1_000, refused),
            sent(21, "stop-exec_4-retry-1", 70_000, None),
        ],
        // Another task's cancel stop, retried.
        vec![
            sent(20, "cancel-stop-70-exec_3", 1_000, refused),
            sent(21, "stop-exec_3-retry-1", 70_000, None),
        ],
        // Not a retry key.
        vec![
            sent(20, "cancel-stop-7-exec_3", 1_000, refused),
            sent(21, "stop-exec_3-retry-x", 70_000, None),
        ],
    ] {
        let plan = orders(&after_cancel(false), &[resumed(dispatched.clone())]);
        assert_eq!(plan.len(), 1, "{dispatched:?}: {plan:?}");
        assert_eq!(plan[0].key, "cancel-stop-7-exec_5", "{dispatched:?}");
        assert_eq!(plan[0].action, CommandAction::Stop {});
    }
}

/// GitHub #76, 2026-11-20: a notice a busy pane refused is retried on
/// the doubling wait ([`retry_wait_ms`]), never once a pass, and
/// under the next unused key.
#[test]
fn a_notice_a_busy_pane_refused_waits_before_its_next_try() {
    let busy = "pane state Busy does not accept input: the input typed last has not been \
                answered yet";
    // Judged at its prompt, but the pane was mid-turn when typed into.
    let mut facts = worker(true, true);
    facts.last_delivery = Some("deliver-7-0".to_string());
    facts.execution_id = Some("exec_5".to_string());
    facts
        .dispatched
        .push(sent(20, "cancel-stop-7-exec_3", 500, None));
    facts
        .dispatched
        .push(sent(30, "cancel-notice-7-0", 1_000, Some(busy)));
    let wait = retry_wait_ms(1);
    assert!(wait > 1, "a wait to obey");
    for now in [1_000, 1_001, 1_000 + wait - 1] {
        assert!(
            crate::deliver::orders(&after_cancel(false), &[facts.clone()], now).is_empty(),
            "no notice before its wait has passed, at {now}"
        );
    }
    let retry = crate::deliver::orders(&after_cancel(false), &[facts.clone()], 1_000 + wait);
    assert_eq!(retry.len(), 1, "{retry:?}");
    assert_eq!(retry[0].key, "cancel-notice-7-1");
    assert!(matches!(retry[0].action, CommandAction::Input { .. }));

    // Its second refusal doubles the wait.
    facts
        .dispatched
        .push(sent(31, "cancel-notice-7-1", 2_000_000, Some(busy)));
    let wait = retry_wait_ms(2);
    assert!(
        crate::deliver::orders(&after_cancel(false), &[facts.clone()], 2_000_000 + wait - 1)
            .is_empty(),
        "the second wait is longer"
    );
    let retry = crate::deliver::orders(&after_cancel(false), &[facts], 2_000_000 + wait);
    assert_eq!(retry.len(), 1, "{retry:?}");
    assert_eq!(retry[0].key, "cancel-notice-7-2");
}

/// Every pass after the first sends nothing new: a stop submitted (in
/// flight, or being pursued), a notice in flight, a worker told.
#[test]
fn a_second_pass_after_a_cancel_sends_nothing_new() {
    let mut stopping = working();
    stopping.command_state = crate::dispatch::DispatchCommandState::Open;
    assert!(orders(&after_cancel(false), &[stopping]).is_empty());
    let mut pursued = working();
    pursued
        .stops
        .push(failed_switch("cancel-stop-7-exec_3", 1_000));
    assert!(orders(&after_cancel(false), &[pursued]).is_empty());
    let told = Work {
        cancelled: vec![cancelled(true)],
        ..Work::default()
    };
    for facts in [working(), stopped(), worker(true, true)] {
        assert!(orders(&told, &[facts]).is_empty(), "told: nothing more");
    }
}

/// A cancelled task that is not the worker's latest delivery (a later
/// task was delivered since) is not among the cancelled deliveries: its
/// worker is left alone. An ephemeral worker is only stopped, and a
/// retired resident is stopped, never told.
#[test]
fn only_a_residents_latest_cancelled_delivery_is_told_and_others_are_only_stopped() {
    let mut later = worker(true, false);
    later.last_delivery = Some("deliver-9-0".to_string());
    let not_latest = Work {
        tasks: vec![
            task(7, TaskState::Cancelled, "resident"),
            task(9, TaskState::Delivered, "resident"),
        ],
        ..Work::default()
    };
    assert!(orders(&not_latest, &[later]).is_empty());

    let ephemeral = work(vec![task(4, TaskState::Cancelled, "ephemeral")]);
    let plan = orders(&ephemeral, &[working()]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].key, "retire-task-4");
    assert_eq!(plan[0].action, CommandAction::Stop {});
    assert!(orders(&ephemeral, &[stopped()]).is_empty(), "not told");

    let retired = Work {
        retired: vec![(
            "agent_resident_core".to_string(),
            "session_resident_core".to_string(),
        )],
        ..Work::default()
    };
    let plan = orders(&retired, &[working()]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].action, CommandAction::Stop {});
    assert!(
        orders(&retired, &[stopped()]).is_empty(),
        "not resumed to be told"
    );
}

/// An abort over budget says so in the notice.
#[test]
fn the_notice_of_an_abort_says_who_cancelled_and_why() {
    let mut aborted = cancelled(false);
    aborted.closed_by = Some("task.aborted".to_string());
    aborted.reason = Some("over budget: 5 hours".to_string());
    let text = cancel_notice(&aborted);
    assert!(
        text.contains("cancelled by the integrator (over budget: 5 hours)"),
        "{text}"
    );
}

/// A yield says why in the notice: the integrator's cancel, or an
/// abort that yielded as well; a human's cancel names no reason.
#[test]
fn the_notice_of_a_yield_gives_its_reason() {
    let why = "objective 19 had 3 failed attempts since its last turn (conflict, conflict, \
               rejected); task #7 yields its slot to the next objective, its work set aside";
    let mut yielded = cancelled(false);
    yielded.reason = Some(why.to_string());
    yielded.yielded = true;
    let text = cancel_notice(&yielded);
    assert!(
        text.contains(&format!(
            "was cancelled by the integrator, to yield its objective's slot ({why})"
        )),
        "{text}"
    );
    let mut aborted = cancelled(false);
    aborted.closed_by = Some("task.aborted".to_string());
    aborted.reason = Some("the task worked past its 60-minute budget".to_string());
    aborted.yielded = true;
    aborted.yield_reason = Some(why.to_string());
    let text = cancel_notice(&aborted);
    assert!(
        text.contains(&format!(
            "by the integrator (the task worked past its 60-minute budget); it also yields \
             its objective's slot ({why})"
        )),
        "{text}"
    );
    let mut human = cancelled(false);
    human.reason = Some("not needed".to_string());
    assert!(!cancel_notice(&human).contains("not needed"));
}
