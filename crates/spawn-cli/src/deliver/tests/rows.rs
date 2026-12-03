#![cfg(test)]

use super::super::cancel::{CancelledBy, cancel_notice};
use super::super::orders::reassign_held;
use super::super::rows::{Predecessor, TaskRow};
use super::super::work::{Work, check_rows, duplicate_in_flight};
use super::cancelled;
use serde_json::json;

/// A delivery row as `DELIVERY_TASKS` writes it (every key present,
/// null where it names nothing), with `fields` over it.
fn delivery_row(fields: &serde_json::Value) -> TaskRow {
    let mut row = json!({"id": 9, "mission_id": 1, "kind": "ephemeral",
                         "agent_id": "agent_worker_task_9", "session_id": "session_worker_task_9",
                         "brief": "b", "state": "assigned", "revisions": 0,
                         "review_note": null, "delivered_at_ms": null, "model": "default",
                         "reissue_of": null, "reassign_of": null, "pinned": false,
                         "preset_id": null, "preset_engine": null, "preset_model_label": null,
                         "reassign_from_session": null, "reassigned_as": null,
                         "reassigned_to_session": null, "restart": null,
                         "reissued_attempts": null, "mission_text": "m", "gated": false,
                         "mission_state": "open", "mission_halted": false,
                         "charter": null, "resident": null, "reassign_from_job": null,
                         "remote_placement": false});
    for (key, value) in fields.as_object().expect("fields") {
        row[key] = value.clone();
    }
    serde_json::from_value(row).expect("a delivery row reads")
}

/// Phase 3: a task its mission places on a node (`objectives.placement`
/// `remote`) is a node's work from its first delivery, so nothing here
/// delivers it, restarts it, holds a session in flight for it, retires a
/// worker for it or re-issues a delivery of it; the same task placed here
/// is delivered and restarted.
#[test]
fn a_task_placed_on_a_node_is_delivered_nothing_here() {
    let placed = delivery_row(&json!({"remote_placement": true}));
    let here = delivery_row(&json!({}));
    assert!(placed.is_a_nodes_work() && !here.is_a_nodes_work());
    assert!(!placed.reissuable() && here.reissuable());
    assert!(
        super::orders(&super::work(vec![placed]), &[]).is_empty(),
        "nothing here delivers a task placed on a node"
    );
    assert!(
        !super::orders(&super::work(vec![here]), &[]).is_empty(),
        "the same task placed here is delivered"
    );
    // Delivered: its session here runs none of it, so nothing waits on it
    // and its restart stops and resumes nothing here.
    let mut facts = super::worker(true, false);
    facts.session_id = "session_worker_task_9".to_string();
    facts.agent_id = "agent_worker_task_9".to_string();
    let restart = json!({"n": 1, "execution_id": "exec_3", "by": "owner", "reason": "stuck"});
    let working = super::work(vec![delivery_row(
        &json!({"state": "delivered", "remote_placement": true, "restart": restart}),
    )]);
    assert!(
        working.in_flight().is_empty(),
        "no session here is in flight"
    );
    assert!(working.serves_a_node("session_worker_task_9"));
    assert!(
        super::orders(&working, &[facts.clone()]).is_empty(),
        "a restart of a node's work stops nothing here"
    );
    let working_here = super::work(vec![delivery_row(
        &json!({"state": "delivered", "restart": restart}),
    )]);
    assert_eq!(working_here.in_flight().len(), 1);
    assert!(
        !super::orders(&working_here, &[facts]).is_empty(),
        "the same restart here stops the worker"
    );
    // Finished: a worker here is retired only for work done here.
    assert!(
        !delivery_row(&json!({"state": "landed", "remote_placement": true}))
            .retires_its_worker_here()
    );
    assert!(delivery_row(&json!({"state": "landed"})).retires_its_worker_here());
}

/// AR-5C: a task reassigned from a node's work waits for no worker here,
/// even while the old task's session here runs: none here ran that task.
/// Reassigned from work done here, the same task waits for that worker.
#[test]
fn a_task_reassigned_from_a_node_waits_for_no_worker_here() {
    let mut old = super::worker(true, false);
    old.session_id = "session_worker_task_7".to_string();
    let facts = std::collections::BTreeMap::from([(old.session_id.as_str(), &old)]);
    let here = delivery_row(&json!({"reassign_of": 7,
                                   "reassign_from_session": "session_worker_task_7"}));
    assert!(reassign_held(&here, &facts), "held by the worker here");
    let from_node = delivery_row(&json!({"reassign_of": 7,
                                        "reassign_from_session": "session_worker_task_7",
                                        "reassign_from_job": "agent-0123456789ab-k3x9q2ma"}));
    assert!(!reassign_held(&from_node, &facts), "held by nothing");
}

/// A first assignment, a re-issue (with its attempts, or a record
/// without them) and a reassign (with its old worker, or none left)
/// each read as their [`Predecessor`], and the readers follow it.
#[test]
fn a_delivery_row_reads_as_its_predecessor() {
    let attempt = json!({"command": 3, "key": "deliver-8-0", "error": "busy"});
    let first = delivery_row(&json!({}));
    assert_eq!(first.predecessor(), Ok(None));
    assert!(first.reissuable());

    let reissue = delivery_row(&json!({"reissue_of": 8, "reissued_attempts": [attempt]}));
    let Ok(Some(Predecessor::Reissue { of: 8, attempts })) = reissue.predecessor() else {
        panic!("a re-issue: {:?}", reissue.predecessor());
    };
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].key, "deliver-8-0");
    assert!(!reissue.reissuable(), "a re-issue is not re-issued again");
    let bare = delivery_row(&json!({"reissue_of": 8}));
    assert_eq!(
        bare.predecessor(),
        Ok(Some(Predecessor::Reissue {
            of: 8,
            attempts: &[]
        }))
    );

    let reassign = delivery_row(&json!({"reassign_of": 7,
                                       "reassign_from_session": "session_worker_task_7"}));
    assert_eq!(
        reassign.predecessor(),
        Ok(Some(Predecessor::Reassign {
            of: 7,
            from_session: Some("session_worker_task_7")
        }))
    );
    assert!(
        reassign.reissuable(),
        "a reassign is no re-issue itself: its spent first delivery is re-issued"
    );
    let gone = delivery_row(&json!({"reassign_of": 7}));
    assert_eq!(
        gone.predecessor(),
        Ok(Some(Predecessor::Reassign {
            of: 7,
            from_session: None
        }))
    );
    assert!(
        !reassign_held(&gone, &std::collections::BTreeMap::new()),
        "no old worker to wait for"
    );
    let work = Work {
        tasks: vec![delivery_row(&json!({"id": 5, "state": "delivered"}))],
        ..Work::default()
    };
    for row in [&reissue, &reassign] {
        assert!(
            duplicate_in_flight(&work, row).is_none(),
            "a task with a predecessor is never held as a duplicate"
        );
    }
    assert_eq!(
        duplicate_in_flight(&work, &first).map(|task| task.id),
        Some(5)
    );
}

/// What `DELIVERY_TASKS` never yields reads as no predecessor: both
/// lineage fields, attempts without a re-issue, an old worker without a
/// reassign; and the load refuses it, as it refuses a reassign named by
/// half, in either table.
#[test]
fn a_delivery_row_no_query_yields_is_refused() {
    let attempts = json!([{"key": "deliver-8-0"}]);
    for (fields, says) in [
        (
            json!({"reissue_of": 8, "reassign_of": 7}),
            "name two earlier tasks",
        ),
        (
            json!({"reissued_attempts": attempts}),
            "belongs to a re-issue",
        ),
        (
            json!({"reassign_from_session": "s"}),
            "belongs to a re-issue",
        ),
        (
            json!({"reassign_of": 7, "reissued_attempts": attempts}),
            "belongs to a re-issue",
        ),
        (
            json!({"reissue_of": 8, "reassign_from_session": "s"}),
            "belongs to a re-issue",
        ),
    ] {
        let row = delivery_row(&fields);
        let error = row.predecessor().expect_err("refused");
        assert!(error.contains(says), "{fields}: {error}");
        assert!(!row.reissuable(), "{fields}: never re-issued on a guess");
        let error = check_rows(&[row], &[]).expect_err("the load refuses it");
        assert!(error.starts_with("delivery rows: task 9"), "{error}");
    }
    for (task, session) in [(Some(10), None), (None, Some("session_worker_task_10"))] {
        let row = delivery_row(&json!({"reassigned_as": task, "reassigned_to_session": session}));
        let error = check_rows(&[row], &[]).expect_err("half a reassign");
        assert!(error.contains("both or neither"), "{error}");
        let mut half = cancelled(false);
        half.reassigned_as = task;
        half.reassigned_to_session = session.map(str::to_string);
        let error = check_rows(&[], &[half]).expect_err("half a reassign");
        assert!(error.starts_with("cancelled deliveries: task 7"), "{error}");
    }
    let mut whole = cancelled(false);
    whole.reassigned_as = Some(10);
    whole.reassigned_to_session = Some("session_worker_task_10".to_string());
    let reassigned = delivery_row(&json!({"reassigned_as": 10,
                                         "reassigned_to_session": "session_worker_task_10"}));
    assert_eq!(
        check_rows(
            &[reassigned, delivery_row(&json!({}))],
            &[whole, cancelled(true)]
        ),
        Ok(())
    );
}

/// Every combination of a cancelled task's last record, reason,
/// `yielded` and `yield_reason` reads as one [`CancelledBy`], the same
/// one its notice tells.
#[test]
fn a_cancelled_task_reads_as_who_cancelled_it() {
    let read = |closed_by: Option<&str>,
                reason: Option<&str>,
                yielded: bool,
                yield_reason: Option<&str>| {
        let mut row = cancelled(false);
        row.closed_by = closed_by.map(str::to_string);
        row.reason = reason.map(str::to_string);
        row.yielded = yielded;
        row.yield_reason = yield_reason.map(str::to_string);
        row.reassigned_as = Some(12);
        row.reassigned_to_session = Some("session_worker_task_12".to_string());
        let by = row.cancelled_by();
        let owned = match by {
            CancelledBy::Abort {
                reason,
                yield_reason,
            } => (
                "abort",
                reason.map(str::to_string),
                yield_reason.map(str::to_string),
                None,
            ),
            CancelledBy::Yield { reason } => ("yield", Some(reason.to_string()), None, None),
            CancelledBy::Other { reassigned_as } => ("other", None, None, reassigned_as),
        };
        (owned, cancel_notice(&row))
    };
    let abort = Some("task.aborted");
    let cancel = Some("task.cancelled");
    let cases = [
        (
            (abort, Some("over"), false, None),
            ("abort", Some("over"), None, None),
        ),
        ((abort, None, false, None), ("abort", None, None, None)),
        (
            (abort, Some("over"), true, Some("slot")),
            ("abort", Some("over"), Some("slot"), None),
        ),
        (
            (abort, Some("over"), false, Some("slot")),
            ("abort", Some("over"), None, None),
        ),
        (
            (cancel, Some("slot"), true, None),
            ("yield", Some("slot"), None, None),
        ),
        ((cancel, None, true, None), ("other", None, None, Some(12))),
        (
            (cancel, Some("not needed"), false, None),
            ("other", None, None, Some(12)),
        ),
        (
            (Some("task.over_budget"), Some("cost"), true, None),
            ("other", None, None, Some(12)),
        ),
        ((None, None, false, None), ("other", None, None, Some(12))),
    ];
    for ((closed_by, reason, yielded, yield_reason), (kind, why, also, new)) in cases {
        let (read, notice) = read(closed_by, reason, yielded, yield_reason);
        let expected = (kind, why.map(str::to_string), also.map(str::to_string), new);
        assert_eq!(
            read, expected,
            "{closed_by:?} {reason:?} {yielded} {yield_reason:?}"
        );
        let says = match kind {
            "abort" => "by the integrator",
            "yield" => "to yield its objective's slot (slot)",
            _ => "reassigned to a fresh worker as task #12",
        };
        assert!(notice.contains(says), "{notice}");
        assert_eq!(
            notice.contains("it also yields"),
            also.is_some(),
            "{notice}"
        );
    }
}
