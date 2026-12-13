#![cfg(test)]

use super::super::news::{News, news_items};
use super::super::rows::TaskRow;
use super::super::work::Work;
use super::{orders, task, work, worker};
use crate::dispatch::{Facts, Why};
use serde_json::json;
use spawn_core::command::CommandAction;
use spawn_core::event::ModelProfile;
use spawn_core::mission::TaskState;

#[test]
fn a_resident_that_ran_before_is_resumed_not_restarted() {
    let plan = orders(
        &work(vec![task(4, TaskState::Assigned, "resident")]),
        &[worker(false, false)],
    );
    assert!(matches!(plan[0].action, CommandAction::Resume { .. }));
}

#[test]
fn a_cheap_task_starts_and_resumes_its_worker_on_the_cheap_profile() {
    let cheap = TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "ephemeral")
    };
    let started = orders(&work(vec![cheap.clone()]), &[]);
    assert!(matches!(
        started[0].action,
        CommandAction::Start {
            model: Some(ModelProfile::Cheap),
            ..
        }
    ));
    let resumed = orders(&work(vec![cheap]), &[worker(false, false)]);
    assert!(matches!(
        resumed[0].action,
        CommandAction::Resume {
            model: Some(ModelProfile::Cheap),
            ..
        }
    ));
    // A default task names its profile too: a worker that last ran
    // cheap does not stay cheap for it.
    let plain = orders(
        &work(vec![task(5, TaskState::Assigned, "resident")]),
        &[worker(false, false)],
    );
    assert!(matches!(
        plain[0].action,
        CommandAction::Resume {
            model: Some(ModelProfile::Default),
            ..
        }
    ));
}

#[test]
fn a_live_worker_on_another_profile_is_stopped_when_idle_then_resumed() {
    let cheap = TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "resident")
    };
    assert!(orders(&work(vec![cheap.clone()]), &[worker(true, false)]).is_empty());
    let plan = orders(&work(vec![cheap.clone()]), &[worker(true, true)]);
    assert_eq!(plan.len(), 1);
    assert!(matches!(plan[0].action, CommandAction::Stop {}));
    assert_eq!(plan[0].key, "switch-model-4-0");
    // On the task's profile already: typed in as usual.
    let on_cheap = Facts {
        model: ModelProfile::Cheap,
        ..worker(true, true)
    };
    let plan = orders(&work(vec![cheap]), &[on_cheap]);
    assert!(matches!(plan[0].action, CommandAction::Input { .. }));
}

#[test]
fn a_live_worker_gets_the_task_only_when_idle() {
    let tasks = vec![task(4, TaskState::Assigned, "resident")];
    assert!(orders(&work(tasks.clone()), &[worker(true, false)]).is_empty());
    let plan = orders(&work(tasks), &[worker(true, true)]);
    assert!(matches!(plan[0].action, CommandAction::Input { .. }));
}

#[test]
fn one_task_in_flight_per_worker() {
    let tasks = vec![
        task(3, TaskState::Delivered, "resident"),
        task(4, TaskState::Assigned, "resident"),
    ];
    assert!(orders(&work(tasks), &[worker(true, true)]).is_empty());
    let queued = vec![
        task(4, TaskState::Assigned, "resident"),
        task(5, TaskState::Assigned, "resident"),
    ];
    let plan = orders(&work(queued), &[worker(true, true)]);
    assert_eq!(plan.len(), 1, "oldest first, one at a time");
    assert_eq!(plan[0].task, Some(4));
}

#[test]
fn the_next_task_waits_for_the_review() {
    let tasks = vec![
        task(3, TaskState::Reported, "resident"),
        task(4, TaskState::Assigned, "resident"),
    ];
    assert!(orders(&work(tasks), &[worker(true, true)]).is_empty());
    let mut revise = task(3, TaskState::Revise, "resident");
    revise.revisions = 1;
    let tasks = vec![revise, task(4, TaskState::Assigned, "resident")];
    let plan = orders(&work(tasks), &[worker(true, true)]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].task, Some(3), "the revision goes first");
}

/// AR-5C: a task sent back from a node's work is never delivered here: its
/// revision goes to a node by `spawn task remote`. Sent back from work
/// done here, the same task is delivered again.
#[test]
fn a_revision_of_a_nodes_work_is_never_delivered_here() {
    let mut revise = task(4, TaskState::Revise, "resident");
    revise.revisions = 1;
    let here = work(vec![revise.clone()]);
    assert!(super::super::orders::next_up(&here).contains(&4));
    assert_eq!(orders(&here, &[worker(true, true)])[0].key, "deliver-4-1");
    revise.remote_job = Some("agent-0123456789ab-k3x9q2ma".to_string());
    let remote = work(vec![revise]);
    assert!(super::super::orders::next_up(&remote).is_empty());
    assert!(orders(&remote, &[worker(true, true)]).is_empty());
}

#[test]
fn a_task_sent_back_carries_the_note() {
    let mut revise = task(4, TaskState::Revise, "resident");
    revise.revisions = 1;
    let plan = orders(&work(vec![revise]), &[worker(true, true)]);
    assert_eq!(plan[0].key, "deliver-4-1");
    let CommandAction::Input { text, .. } = &plan[0].action else {
        panic!("typed");
    };
    assert!(text.contains("tests fail"));
    assert!(
        text.ends_with(
            "Fix it, then rewrite `.spawn/report.md` once, when everything is done (draft \
             anywhere else)."
        ),
        "{text}"
    );
    // Typed into a prompt that may hold an open question: it says first
    // that it is no answer.
    assert!(
        text.starts_with(
            "[Review of your report on task #4 — this is not an answer to any question you asked]\n"
        ),
        "{text}"
    );
}

#[test]
fn an_accepted_ephemeral_worker_is_stopped() {
    let mut done = task(4, TaskState::Accepted, "ephemeral");
    done.resident = None;
    let plan = orders(&work(vec![done]), &[worker(true, true)]);
    assert_eq!(plan[0].action, CommandAction::Stop {});
    let resident = task(5, TaskState::Accepted, "resident");
    assert!(orders(&work(vec![resident]), &[worker(true, true)]).is_empty());
}

#[test]
fn gated_work_keeps_its_worker_until_it_lands() {
    let mut accepted = task(4, TaskState::Accepted, "ephemeral");
    accepted.gated = true;
    let next = task(6, TaskState::Assigned, "ephemeral");
    let plan = orders(
        &work(vec![accepted.clone(), next.clone()]),
        &[worker(true, true)],
    );
    assert!(
        plan.is_empty(),
        "no stop, and no next task, before landing: {plan:?}"
    );

    let mut landing = accepted.clone();
    landing.state = TaskState::Landing;
    assert!(orders(&work(vec![landing, next.clone()]), &[worker(true, true)]).is_empty());

    let mut landed = accepted;
    landed.state = TaskState::Landed;
    let plan = orders(&work(vec![landed]), &[worker(true, true)]);
    assert_eq!(plan[0].action, CommandAction::Stop {});
}

#[test]
fn missions_reports_and_human_messages_become_digest_items() {
    let news: News = serde_json::from_value(json!({
        "missions": [{"id": 2, "text": "Ship it", "origin": "human"}],
        "reports": [{"id": 7, "mission_id": 2, "kind": "ephemeral", "revisions": 1,
                     "session_id": "session_worker_x_7", "report": "## Outcome\ndone"}],
        "approved": [{"name": "core"}],
        "human": [{"command_id": 40, "session_id": "session_worker_x_7", "text": "use eu"}],
    }))
    .expect("the shape mission_news returns");
    let items = news_items(
        &Work {
            news,
            ..Work::default()
        },
        &[],
    );
    let whys: Vec<Why> = items.iter().map(|item| item.why).collect();
    assert_eq!(
        whys,
        vec![Why::Mission, Why::Report, Why::Approved, Why::Human]
    );
    assert_eq!(
        items[1].tag(),
        "session_worker_x_7 report-7-1",
        "a report after a revision is news again"
    );
    assert!(items[1].line.contains("## Outcome done"));
    assert!(
        items[1].line.contains("`task accept --id 7 --revision 1`"),
        "the review names the revision it read: {}",
        items[1].line
    );
}

#[test]
fn conflicting_contracted_tasks_wait_behind_wave_zero() {
    use spawn_core::coord::{Canonical, FileLockLease, LeaseMode, LeasePath, RepoPath};

    fn contracted_with_lease(
        id: i64,
        state: TaskState,
        session: &str,
        lease_path: &str,
        mode: LeaseMode,
    ) -> TaskRow {
        let mut held = super::stub::held(id, None);
        held.contract.leases = [FileLockLease {
            path: LeasePath::Dir(RepoPath::new(lease_path).expect("repo path")),
            mode,
        }]
        .into_iter()
        .collect();
        held.digest = held.contract.digest().expect("contract digest");
        let mut row = task(id, state, "ephemeral");
        row.session_id = session.to_string();
        row.agent_id = format!("agent_{id}");
        row.contract = Some(held);
        row
    }

    // Two Assigned tasks holding overlapping exclusive leases: only lower id enters wave 0.
    let w = work(vec![
        contracted_with_lease(
            10,
            TaskState::Assigned,
            "s1",
            "crates/shared",
            LeaseMode::Exclusive,
        ),
        contracted_with_lease(
            11,
            TaskState::Assigned,
            "s2",
            "crates/shared/sub",
            LeaseMode::Exclusive,
        ),
        contracted_with_lease(
            12,
            TaskState::Assigned,
            "s3",
            "crates/disjoint",
            LeaseMode::Exclusive,
        ),
    ]);
    let frontier = super::super::orders::next_up(&w);
    assert!(frontier.contains(&10));
    assert!(!frontier.contains(&11), "11 collides with wave-0 task 10");
    assert!(frontier.contains(&12), "12 is disjoint and joins wave 0");

    // Once 10 is Delivered (in flight), 11 still waits until 10 lands or cancels.
    let w_inflight = work(vec![
        contracted_with_lease(
            10,
            TaskState::Delivered,
            "s1",
            "crates/shared",
            LeaseMode::Exclusive,
        ),
        contracted_with_lease(
            11,
            TaskState::Assigned,
            "s2",
            "crates/shared/sub",
            LeaseMode::Exclusive,
        ),
        contracted_with_lease(
            12,
            TaskState::Assigned,
            "s3",
            "crates/disjoint",
            LeaseMode::Exclusive,
        ),
    ]);
    let after = super::super::orders::next_up(&w_inflight);
    assert!(!after.contains(&11));
    assert!(after.contains(&12));

    // Shared leases run in parallel inside the same wave.
    let w_shared = work(vec![
        contracted_with_lease(
            20,
            TaskState::Assigned,
            "s1",
            "docs/spec",
            LeaseMode::Shared,
        ),
        contracted_with_lease(
            21,
            TaskState::Assigned,
            "s2",
            "docs/spec",
            LeaseMode::Shared,
        ),
    ]);
    let shared_frontier = super::super::orders::next_up(&w_shared);
    assert!(shared_frontier.contains(&20) && shared_frontier.contains(&21));
}
