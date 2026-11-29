#![cfg(test)]

use super::super::news::news_items;
use super::super::status::delivery_status;
use super::super::waits::{NOT_READY_RETRY_MS, not_ready_streak_diagnostic, parse_not_ready_ms};
use super::super::work::duplicate_in_flight;
use super::{orders, sent, task, with, worker};
use crate::dispatch::{Sent, Why};
use spawn_core::mission::TaskState;

#[test]
fn parse_not_ready_ms_honors_short_intervals_and_rejects_typos() {
    assert_eq!(parse_not_ready_ms(None), (NOT_READY_RETRY_MS, None));
    assert_eq!(parse_not_ready_ms(Some(" 500 ")), (500, None));
    assert_eq!(parse_not_ready_ms(Some("100")), (100, None));
    let (fallback, warn) = parse_not_ready_ms(Some("5"));
    assert_eq!(fallback, NOT_READY_RETRY_MS);
    assert!(warn.is_some());
}

#[test]
fn not_ready_streak_diagnostic_fires_at_threshold_and_flags_ready_pane_stalls() {
    let ready_err = "pane state Ready does not accept input: the input typed last has not \
                     been answered yet";
    let busy_err = "pane state Busy does not accept input";
    let four: Vec<Sent> = (0..4)
        .map(|i| {
            sent(
                i + 1,
                &format!("deliver-9-0-r{i}"),
                1_000 + i,
                Some(ready_err),
            )
        })
        .collect();
    let four_refs: Vec<&Sent> = four.iter().collect();
    assert_eq!(
        not_ready_streak_diagnostic("session_resident_core", &four_refs),
        None
    );

    let mut five = four;
    five.push(sent(5, "deliver-9-0-r4", 1_010, Some(ready_err)));
    let five_refs: Vec<&Sent> = five.iter().collect();
    let diag =
        not_ready_streak_diagnostic("session_resident_core", &five_refs).expect("threshold hit");
    assert!(diag.contains("warning=pane_not_ready_streak"), "{diag}");
    assert!(diag.contains("consecutive=5 same_cause=5"), "{diag}");
    assert!(diag.contains("ready_pane_stall=true"), "{diag}");

    // Delivery status surfaces the streak warning before giving up.
    let mut facts = worker(true, true);
    facts.dispatched = five
        .into_iter()
        .enumerate()
        .map(|(idx, mut s)| {
            s.key = if idx == 0 {
                "deliver-9-0".to_string()
            } else {
                format!("deliver-9-0-retry-{idx}")
            };
            s
        })
        .collect();
    let work = with(vec![task(9, TaskState::Assigned, "resident")], None);
    let status = delivery_status(&work, &work.tasks[0], Some(&facts), 2_000);
    assert!(!status.given_up);
    assert!(
        status.line.contains("warning=pane_not_ready_streak"),
        "{}",
        status.line
    );
    assert!(
        status.line.contains("ready_pane_stall=true"),
        "{}",
        status.line
    );

    // Busy failures set ready_pane_stall=false.
    let busy: Vec<Sent> = (0..5)
        .map(|i| {
            sent(
                i + 1,
                &format!("deliver-9-0-b{i}"),
                1_000 + i,
                Some(busy_err),
            )
        })
        .collect();
    let busy_refs: Vec<&Sent> = busy.iter().collect();
    let busy_diag = not_ready_streak_diagnostic("session_resident_core", &busy_refs).expect("diag");
    assert!(busy_diag.contains("ready_pane_stall=false"), "{busy_diag}");
}

#[test]
fn duplicate_in_flight_brief_holds_redispatch_and_surfaces_collision() {
    let mut active = task(10, TaskState::Delivered, "ephemeral");
    active.agent_id = "agent_worker_10".to_string();
    active.session_id = "session_worker_10".to_string();
    active.resident = None;
    active.charter = None;
    active.brief = "Audit arxiv\n  corpus & judge".to_string();

    let mut dup = task(11, TaskState::Assigned, "ephemeral");
    dup.agent_id = "agent_worker_11".to_string();
    dup.session_id = "session_worker_11".to_string();
    dup.resident = None;
    dup.charter = None;
    dup.brief = "  Audit   arxiv corpus & judge  ".to_string();

    let mut distinct = task(12, TaskState::Assigned, "ephemeral");
    distinct.agent_id = "agent_worker_12".to_string();
    distinct.session_id = "session_worker_12".to_string();
    distinct.resident = None;
    distinct.charter = None;
    distinct.brief = "Different task brief".to_string();

    let mut other_mission = task(13, TaskState::Assigned, "ephemeral");
    other_mission.mission_id = 2;
    other_mission.agent_id = "agent_worker_13".to_string();
    other_mission.session_id = "session_worker_13".to_string();
    other_mission.resident = None;
    other_mission.charter = None;
    other_mission.brief = active.brief.clone();

    let work = with(
        vec![
            active.clone(),
            dup.clone(),
            distinct.clone(),
            other_mission.clone(),
        ],
        None,
    );
    let built = orders(&work, &[]);
    let dispatched_tasks: Vec<i64> = built.iter().filter_map(|order| order.task).collect();
    assert!(
        !dispatched_tasks.contains(&11),
        "duplicate brief must not be dispatched while #10 is delivered: {built:?}"
    );
    assert!(dispatched_tasks.contains(&12));
    assert!(dispatched_tasks.contains(&13));

    let status = delivery_status(&work, &dup, None, 1_000);
    assert!(status.given_up);
    assert!(status.line.contains("task #10"), "{}", status.line);

    let escalations = news_items(&work, &[]);
    assert!(
        escalations
            .iter()
            .any(|item| item.id == "duplicate-brief-11-10" && item.why == Why::DeliveryFailed),
        "{escalations:?}"
    );

    // Reassign and finished states are never blocked.
    let mut reassign = dup.clone();
    reassign.reassign_of = Some(10);
    assert!(duplicate_in_flight(&work, &reassign).is_none());

    let mut done = active;
    done.state = TaskState::Reported;
    let resolved_work = with(vec![done, dup.clone()], None);
    assert!(duplicate_in_flight(&resolved_work, &dup).is_none());
    let resolved_orders = orders(&resolved_work, &[]);
    assert!(resolved_orders.iter().any(|order| order.task == Some(11)));
}
