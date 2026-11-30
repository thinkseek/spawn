#![cfg(test)]

//! The dispatcher's answers to drift: one per task, most disruptive first.

use spawn_core::coord::{DriftAction, DriftCause, NonEmpty, Replan, RepoPath, Sha256};
use spawn_core::id::CommitId;
use spawn_postgres::PendingDrift;

use super::{Answer, answers, escalations, note_key};
use crate::dispatch::Why;

fn paths(list: &[&str]) -> NonEmpty<std::collections::BTreeSet<RepoPath>> {
    NonEmpty::new(
        list.iter()
            .map(|path| RepoPath::new(*path).expect("a path"))
            .collect(),
    )
    .expect("paths")
}

fn drift(task: i64, event: i64, action: DriftAction, merged: bool) -> PendingDrift {
    PendingDrift {
        task,
        mission: 7,
        agent_id: format!("agent_worker_{task}"),
        session_id: format!("session_worker_{task}"),
        event,
        cause: DriftCause::MainMoved {
            from: CommitId::new("a".repeat(40)).expect("a commit"),
            to: CommitId::new("b".repeat(40)).expect("a commit"),
            event: event - 1,
        },
        action,
        merged,
    }
}

fn rebase() -> DriftAction {
    DriftAction::Rebase {
        paths: paths(&["docs/feature-map/registry.json"]),
    }
}

fn replan() -> DriftAction {
    DriftAction::Replan(
        Replan::new(paths(&["src/a.rs", "src/b.rs"]), paths(&["src/a.rs"])).expect("a replan"),
    )
}

fn refresh() -> DriftAction {
    DriftAction::RefreshFacts {
        stale: NonEmpty::new([Sha256::of(b"a fact")].into_iter().collect()).expect("a fact"),
    }
}

#[test]
fn a_replan_is_escalated_and_nothing_else_is_done_for_its_task() {
    let drifts = [drift(1, 10, rebase(), false), drift(1, 12, replan(), false)];
    assert_eq!(answers(&drifts), vec![Answer::Replan(&drifts[1])]);
    let items = escalations(&drifts);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].why, Why::Drift);
    assert_eq!(items[0].tag(), "session_worker_1 drift-1-12");
    assert!(
        items[0].line.contains("conflicts with it on src/a.rs;"),
        "{}",
        items[0].line
    );
    assert!(
        items[0]
            .line
            .contains("main moved aaaaaaaaaaaa..bbbbbbbbbbbb")
    );
    assert!(
        !Why::Drift.is_news(),
        "a replan holds until the contract changes"
    );
}

#[test]
fn a_rebase_waits_for_its_merge_and_a_refresh_is_noted_only_as_the_latest() {
    let unmerged = [drift(2, 20, rebase(), false)];
    assert_eq!(answers(&unmerged), vec![Answer::Rebase(&unmerged[0])]);
    assert!(
        escalations(&unmerged).is_empty(),
        "a rebase types nothing and asks no one"
    );
    let merged = [drift(2, 20, rebase(), true)];
    assert!(answers(&merged).is_empty(), "merged since: done");
    let noted = [drift(3, 30, rebase(), true), drift(3, 31, refresh(), false)];
    assert_eq!(answers(&noted), vec![Answer::Refresh(&noted[1])]);
    assert_eq!(note_key(&noted[1]), "drift-note-3-31");
    let superseded = [drift(4, 40, refresh(), false), drift(4, 41, rebase(), true)];
    assert!(
        answers(&superseded).is_empty(),
        "the merge brought the newer facts' files"
    );
    let both = [
        drift(5, 50, refresh(), false),
        drift(6, 60, replan(), false),
    ];
    assert_eq!(
        answers(&both),
        vec![Answer::Refresh(&both[0]), Answer::Replan(&both[1])],
        "one answer per task, by task"
    );
}
