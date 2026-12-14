#![cfg(test)]

use super::super::reports::report_due;
use super::{orders, task, work, worker};
use crate::dispatch::Facts;
use spawn_core::command::CommandAction;
use spawn_core::event::SessionSeq;
use spawn_core::mission::TaskState;
use spawn_core::observation::{Confidence, Observation, SemanticState};

/// A worker at a ready screen, judged idle on it (`TurnStoppedIdle`),
/// whose turn's end the transcript has not given yet: the log's latest
/// turn event is the prompt (`message.received`).
fn ready_screen_before_the_turn_end() -> Facts {
    let mut facts = worker(true, true);
    facts.turn_ended = false;
    facts.checkpoint = Some("c0".to_string());
    facts
}

#[test]
fn no_report_is_collected_on_a_ready_screen_before_the_turns_end() {
    let task = task(7, TaskState::Delivered, "ephemeral");
    let facts = ready_screen_before_the_turn_end();
    assert!(facts.turn_stopped_idle(), "the screen alone says idle");
    assert_eq!(
        facts.report_blocker(),
        Some("turn has not ended in the transcript")
    );
    assert!(!facts.report_due());
    assert!(
        report_due(&task, std::slice::from_ref(&facts)).is_none(),
        "the turn that wrote the report has not ended in the log: its checkpoint may not exist"
    );
}

#[test]
fn a_report_is_collected_after_the_turns_end_with_its_checkpoint() {
    let task = task(7, TaskState::Delivered, "ephemeral");
    let mut facts = ready_screen_before_the_turn_end();
    // The Bridge recorded the turn's checkpoint, then its end: both are
    // newer than the idle judgement, which the Observer (no model judge,
    // the same verdict) does not write again.
    facts.turn_ended = true;
    facts.checkpoint = Some("c1".to_string());
    facts.evidence_seq = Some(8);
    assert!(
        facts.current_observation().is_none(),
        "the judgement is older"
    );
    let rows = [facts];
    let due = report_due(&task, &rows).expect("the turn ended: the report is collected");
    assert_eq!(
        due.checkpoint.as_deref(),
        Some("c1"),
        "the report names the checkpoint of its turn"
    );

    let mut busy = rows[0].clone();
    busy.observation = Some(Observation::basic(
        SemanticState::Working,
        None,
        SessionSeq(9),
        Confidence::new(0.9).expect("valid"),
        "rules",
    ));
    assert_eq!(
        busy.report_blocker(),
        Some("latest observation is not stopped at a prompt")
    );
    assert!(
        report_due(&task, &[busy]).is_none(),
        "a verdict that changed since holds it back"
    );
    let mut answered = rows[0].clone();
    if let Some(observation) = answered.observation.as_mut() {
        observation.fingerprint = Some("asked".to_string());
    }
    assert_eq!(
        answered.report_blocker(),
        Some("observation is stale and model-judged")
    );
    assert!(
        report_due(&task, &[answered]).is_none(),
        "a model's answer is written for every new situation: a stale one waits for the next"
    );
    let mut open = rows[0].clone();
    open.command_state = crate::dispatch::DispatchCommandState::Open;
    assert_eq!(open.report_blocker(), Some("command in flight"));
    assert!(report_due(&task, &[open]).is_none(), "a command in flight");
    let mut gone = rows[0].clone();
    gone.live = false;
    assert_eq!(gone.report_blocker(), Some("worker not live"));
    assert!(report_due(&task, &[gone]).is_none(), "not live");
    let mut unobserved = rows[0].clone();
    unobserved.observation = None;
    assert_eq!(unobserved.report_blocker(), Some("no observation"));
    let mut none = rows[0].clone();
    none.checkpoint = None;
    assert_eq!(
        report_due(&task, std::slice::from_ref(&none)).map(|facts| facts.checkpoint.clone()),
        Some(None),
        "an agent with no checkpoint at all reports a null commit"
    );
}

#[test]
fn a_revision_reaches_a_blocked_worker_at_its_prompt_but_new_work_does_not() {
    let mut blocked = worker(true, true);
    if let Some(observation) = blocked.observation.as_mut() {
        observation.state = SemanticState::Blocked;
    }
    let revise = orders(
        &work(vec![task(7, TaskState::Revise, "resident")]),
        &[blocked.clone()],
    );
    assert_eq!(revise.len(), 1, "the revision is typed in");
    assert!(matches!(revise[0].action, CommandAction::Input { .. }));
    let new = orders(
        &work(vec![task(8, TaskState::Assigned, "resident")]),
        &[blocked],
    );
    assert!(
        new.is_empty(),
        "new work waits for a worker that is not blocked"
    );
}

#[test]
fn new_work_reaches_a_worker_blocked_on_a_task_that_has_closed() {
    let mut blocked = worker(true, true);
    if let Some(observation) = blocked.observation.as_mut() {
        observation.state = SemanticState::Blocked;
    }
    // Delivered more than a day ago: out of `dispatched`'s window.
    blocked.last_delivery = Some("deliver-7-1".to_string());
    let waiting = |closed: TaskState| {
        orders(
            &work(vec![
                task(7, closed, "resident"),
                task(8, TaskState::Assigned, "resident"),
            ]),
            &[blocked.clone()],
        )
    };
    let plan = waiting(TaskState::Landed);
    assert_eq!(plan.len(), 1, "its question was about task 7, which landed");
    assert_eq!(plan[0].task, Some(8));
    assert!(matches!(plan[0].action, CommandAction::Input { .. }));
    assert!(
        waiting(TaskState::Revise)
            .iter()
            .all(|order| order.task != Some(8)),
        "task 7 is still open: no new work"
    );
    let gone = orders(
        &work(vec![task(8, TaskState::Assigned, "resident")]),
        &[blocked.clone()],
    );
    assert_eq!(
        gone.len(),
        1,
        "a landed resident task is not among the rows"
    );
}

#[test]
fn a_new_worker_is_started_with_charter_brief_and_report_contract() {
    let plan = orders(&work(vec![task(4, TaskState::Assigned, "resident")]), &[]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].task, Some(4));
    let CommandAction::Start { prompt, .. } = &plan[0].action else {
        panic!("a start");
    };
    assert!(prompt.contains("Owns spawn-core"));
    assert!(prompt.contains("brief 4"));
    assert!(prompt.contains(".spawn/report.md"));
}
