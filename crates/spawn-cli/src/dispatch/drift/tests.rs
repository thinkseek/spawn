#![cfg(test)]

//! Dispatcher answers to drift: one per task, most disruptive first.

use spawn_core::coord::{DriftAction, DriftCause, NonEmpty, Replan, RepoPath, Sha256};
use spawn_core::id::CommitId;
use spawn_postgres::PendingDrift;

use super::{Answer, NotePlan, answers, escalations, note_key, note_line, note_plan};
use crate::deliver::retry_wait_ms;
use crate::dispatch::{Sent, Why};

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

fn sent(id: i64, key: &str, finished: i64, succeeded: Option<bool>, error: Option<&str>) -> Sent {
    Sent {
        id: Some(id),
        key: key.into(),
        created_at_ms: finished - 1,
        finished_at_ms: Some(finished),
        succeeded,
        error: error.map(str::to_string),
    }
}

#[test]
fn refresh_note_retries_failed_attempts_with_backoff_and_skips_reached() {
    let key = "drift-note-3-31";
    assert_eq!(note_plan(key, &[], 0), NotePlan::Send(key.to_string()));

    let failed = sent(1, key, 1_000, Some(false), Some("pane refused"));
    assert_eq!(
        note_plan(key, std::slice::from_ref(&failed), 1_000),
        NotePlan::Wait
    );
    let due = 1_000 + retry_wait_ms(1);
    assert_eq!(
        note_plan(key, std::slice::from_ref(&failed), due - 1),
        NotePlan::Wait
    );
    assert_eq!(
        note_plan(key, std::slice::from_ref(&failed), due),
        NotePlan::Send(format!("{key}-retry-1"))
    );

    let retry1 = sent(
        2,
        &format!("{key}-retry-1"),
        2_000,
        Some(false),
        Some("still refused"),
    );
    let attempts = [failed.clone(), retry1.clone()];
    assert_eq!(note_plan(key, &attempts, 2_000), NotePlan::Wait);
    let due2 = 2_000 + retry_wait_ms(2);
    assert_eq!(
        note_plan(key, &attempts, due2),
        NotePlan::Send(format!("{key}-retry-2"))
    );

    let retry2 = sent(
        3,
        &format!("{key}-retry-2"),
        3_000,
        Some(false),
        Some("last"),
    );
    let exhausted = [failed, retry1, retry2];
    let plan = note_plan(key, &exhausted, 3_000 + retry_wait_ms(3));
    assert!(
        matches!(plan, NotePlan::Exhausted { attempts: 3, last } if last.key == format!("{key}-retry-2"))
    );

    for reached in [
        sent(4, key, 1_000, Some(true), None),
        sent(5, key, 1_000, None, None),
        sent(
            6,
            key,
            1_000,
            Some(false),
            Some(spawn_core::bridge::MAY_HAVE_TYPED),
        ),
    ] {
        assert!(
            matches!(
                note_plan(key, std::slice::from_ref(&reached), 10_000_000),
                NotePlan::Done
            ),
            "reached attempt must stop retrying: {reached:?}"
        );
    }

    assert_eq!(
        note_line(key, "session_worker_3", true),
        format!("dispatch: {key} -> session_worker_3")
    );
    let unsent = note_line(key, "session_worker_3", false);
    assert!(
        !unsent.contains("->") && unsent.contains("not submitted"),
        "{unsent}"
    );
}
