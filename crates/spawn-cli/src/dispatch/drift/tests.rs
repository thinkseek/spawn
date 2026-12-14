#![cfg(test)]

//! Dispatcher answers to drift: one per task, most disruptive first.

use spawn_core::coord::{DriftAction, DriftCause, NonEmpty, Replan, RepoPath, Sha256};
use spawn_core::id::CommitId;
use spawn_postgres::PendingDrift;

use super::{Answer, answers, escalations, note_key};
use crate::dispatch::Why;

fn paths(list: &[&str]) -> NonEmpty<std::collections::BTreeSet<RepoPath>> {
    NonEmpty::new(list.iter().map(|p| RepoPath::new(*p).unwrap()).collect()).unwrap()
}

fn drift(task: i64, event: i64, action: DriftAction, merged: bool) -> PendingDrift {
    PendingDrift {
        task,
        mission: 7,
        agent_id: format!("agent_worker_{task}"),
        session_id: format!("session_worker_{task}"),
        event,
        cause: DriftCause::MainMoved {
            from: CommitId::new("a".repeat(40)).unwrap(),
            to: CommitId::new("b".repeat(40)).unwrap(),
            event: event - 1,
        },
        action,
        merged,
    }
}

#[test]
fn drift_answer_priority_escalation_and_merge_superseding_contract() {
    let rebase = || DriftAction::Rebase {
        paths: paths(&["docs/feature-map/registry.json"]),
    };
    let replan = || {
        DriftAction::Replan(
            Replan::new(paths(&["src/a.rs", "src/b.rs"]), paths(&["src/a.rs"])).unwrap(),
        )
    };
    let refresh = || DriftAction::RefreshFacts {
        stale: NonEmpty::new([Sha256::of(b"a fact")].into_iter().collect()).unwrap(),
    };

    let drifts = [drift(1, 10, rebase(), false), drift(1, 12, replan(), false)];
    assert_eq!(answers(&drifts), vec![Answer::Replan(&drifts[1])]);
    let items = escalations(&drifts);
    assert_eq!(
        (items.len(), items[0].why, items[0].tag().as_str()),
        (1, Why::Drift, "session_worker_1 drift-1-12")
    );
    assert!(
        items[0].line.contains("conflicts with it on src/a.rs;")
            && items[0]
                .line
                .contains("main moved aaaaaaaaaaaa..bbbbbbbbbbbb")
            && !Why::Drift.is_news()
    );

    let unmerged = [drift(2, 20, rebase(), false)];
    assert_eq!(answers(&unmerged), vec![Answer::Rebase(&unmerged[0])]);
    assert!(escalations(&unmerged).is_empty());
    assert!(answers(&[drift(2, 20, rebase(), true)]).is_empty());

    let noted = [drift(3, 30, rebase(), true), drift(3, 31, refresh(), false)];
    assert_eq!(
        (answers(&noted), note_key(&noted[1]).as_str()),
        (vec![Answer::Refresh(&noted[1])], "drift-note-3-31")
    );
    assert!(answers(&[drift(4, 40, refresh(), false), drift(4, 41, rebase(), true)]).is_empty());

    let both = [
        drift(5, 50, refresh(), false),
        drift(6, 60, replan(), false),
    ];
    assert_eq!(
        answers(&both),
        vec![Answer::Refresh(&both[0]), Answer::Replan(&both[1])]
    );
}
