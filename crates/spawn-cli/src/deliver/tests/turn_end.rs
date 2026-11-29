#![cfg(test)]

use super::super::REPORT;
use super::super::waits::Waits;
use super::{Db, collect, delivered_task, temp_bare_source};
use serde_json::json;
use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};

/// Append a Bridge/Claude fact for the lifecycle regression. Observer
/// facts use `EventLog::append` instead, so their judgement is folded.
fn append_fact(
    db: &Db,
    agent: &str,
    session: &str,
    execution: Option<&str>,
    source: &str,
    kind: &serde_json::Value,
) -> u64 {
    db.client()
        .query_one(
            "insert into spawn_events (agent_id, session_id, execution_id, source, kind,
                                           session_seq, recorded_at_ms)
                 values ($1, $2, $3, $4, $5,
                         (select coalesce(max(session_seq), 0) + 1 from spawn_events
                           where session_id = $2), spawn_now_ms())
                 returning session_seq",
            &[&agent, &session, &execution, &source, &kind],
        )
        .expect("append transcript fact")
        .get::<_, i64>(0)
        .cast_unsigned()
}

/// The whole delivery/report lifecycle through real store transitions and
/// dispatcher passes. A ready screen is not enough; the Bridge's
/// checkpoint and transcript turn end make the same report collectible.
#[allow(clippy::too_many_lines)] // one real lifecycle, kept in record order
#[test]
fn a_successful_delivery_reports_once_after_the_bridge_turn_end() {
    use spawn_core::command::Outcome;
    use spawn_core::event::{EventKind, NewEvent, SessionSeq, Source};
    use spawn_core::id::{AgentId, ExecutionId, SessionId};
    use spawn_core::port::{CommandQueue, EventLog};
    let db = Db::new("report_lifecycle");
    let root = std::env::temp_dir().join(format!(
        "spawn-report-lifecycle-{}-{}",
        std::process::id(),
        db.schema
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    let source = temp_bare_source(&root);
    let mission = db
        .store
        .mission_add("Lifecycle", &json!([source.to_string_lossy()]), "human")
        .expect("mission");
    let task = db
        .store
        .task_assign(mission, "ephemeral", "lifecycle", "brief", "default")
        .expect("task");
    let pass = || {
        crate::dispatch::step(
            &db.store,
            false,
            "spawn",
            Some(&root),
            &crate::disk::Monitor::new(None),
            &crate::dispatch::Bounds::default(),
            Waits::default(),
        )
        .expect("dispatcher pass")
        .0
    };

    let first = pass();
    assert!(
        first
            .iter()
            .any(|line| line.contains(&format!("deliver-{task}-0"))),
        "{first:?}"
    );
    let claimed = db
        .store
        .claim("issue75-test", std::time::Duration::from_mins(1))
        .expect("claim")
        .expect("the delivery command");
    assert_eq!(claimed.action["type"], "start");
    db.store
        .finish(&claimed, &Outcome::Succeeded)
        .expect("successful delivery");
    let second = pass();
    assert!(
        second
            .iter()
            .any(|line| line.contains(&format!("task #{task} delivered"))),
        "{second:?}"
    );
    assert_eq!(db.task(task).0, "delivered");

    let row = db
        .client()
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&task],
        )
        .expect("worker ids");
    let agent: String = row.get(0);
    let session: String = row.get(1);
    let workspace = root.join(&agent);
    std::fs::create_dir_all(workspace.join(".spawn")).expect("workspace");
    std::fs::write(workspace.join(REPORT), "## Outcome\ndone\n").expect("report");

    let execution = "exec_issue75";
    let started_seq = append_fact(
        &db,
        &agent,
        &session,
        Some(execution),
        "bridge",
        &json!({"name": "execution.started", "detail": {
            "engine": "claude", "workspace": workspace, "command_id": claimed.command_id.0,
        }}),
    );
    let mut idle = Observation::basic(
        SemanticState::Waiting,
        None,
        SessionSeq(started_seq),
        Confidence::new(0.9).expect("confidence"),
        "rules",
    );
    idle.ambiguity = Some(Ambiguity::TurnStoppedIdle);
    db.store
        .append(NewEvent {
            agent_id: AgentId::new(agent.clone()).expect("agent id"),
            session_id: SessionId::new(session.clone()).expect("session id"),
            execution_id: Some(ExecutionId::new(execution).expect("execution id")),
            source: Source::Observer,
            source_event_id: Some("issue75-idle".to_string()),
            kind: EventKind::ObservationRecorded { observation: idle },
        })
        .expect("Observer judgement folded into session state");
    let (rows, _) = crate::dispatch::load(&db.store, Waits::default()).expect("facts");
    let facts = rows
        .iter()
        .find(|facts| facts.session_id == session)
        .expect("worker facts");
    assert_eq!(
        facts.report_blocker(),
        Some("turn has not ended in the transcript")
    );
    let ready = pass();
    assert!(
        !ready.iter().any(|line| line.contains("reported")),
        "{ready:?}"
    );
    assert_eq!(db.task(task).0, "delivered");
    assert!(
        workspace.join(REPORT).is_file(),
        "a ready screen alone takes nothing"
    );

    let checkpoint = "0123456789abcdef0123456789abcdef01234567";
    append_fact(
        &db,
        &agent,
        &session,
        Some(execution),
        "bridge",
        &json!({"name": "artifact.committed", "detail": {
            "reason": "turn_stopped", "artifact": {
                "project": "missions", "branch": agent, "commit": checkpoint,
            },
        }}),
    );
    append_fact(
        &db,
        &agent,
        &session,
        Some(execution),
        "claude",
        &json!({"name": "turn.stopped", "detail": {
            "input_tokens": null, "output_tokens": null,
        }}),
    );
    let (rows, _) = crate::dispatch::load(&db.store, Waits::default()).expect("facts");
    let facts = rows
        .iter()
        .find(|facts| facts.session_id == session)
        .expect("worker facts");
    assert!(facts.report_due(), "{:?}", facts.report_blocker());
    assert_eq!(facts.checkpoint.as_deref(), Some(checkpoint));
    let collected = pass();
    assert!(
        collected
            .iter()
            .any(|line| line == &format!("deliver: task #{task} reported")),
        "{collected:?}"
    );
    assert_eq!(db.task(task).0, "reported");
    assert!(!workspace.join(REPORT).exists());
    assert!(
        workspace
            .join(format!(".spawn/reports/task-{task}.md"))
            .is_file()
    );
    assert_eq!(db.records(task, "task.reported")[0]["commit"], checkpoint);

    for _ in 0..2 {
        pass();
    }
    let mut client = db.client();
    let deliveries: i64 = client
        .query_one(
            "select count(*) from spawn_commands where principal = 'spawn-dispatch'
                   and idempotency_key like 'deliver-%'",
            &[],
        )
        .expect("delivery count")
        .get(0);
    let tasks: i64 = client
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&mission],
        )
        .expect("task count")
        .get(0);
    assert_eq!(deliveries, 1, "no blind redelivery on later passes");
    assert_eq!(tasks, 1, "no duplicate task on later passes");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_report_that_only_mentions_pending_in_a_sentence_is_taken() {
    let db = Db::new("unfinished_sentence");
    let (task, facts, root) = delivered_task(&db, "sentence");
    let report = "## Outcome\ndone: the pending payout is settled once.\n\n## What changed\n\
- payouts.ts: a payout still pending after a day is retried.\n\n## Open issues\nnone\n";
    std::fs::write(root.join(&task.agent_id).join(REPORT), report).expect("report");
    let lines = collect(&db, &task, &facts, &root);
    assert_eq!(lines, [format!("deliver: task #{} reported", task.id)]);
    assert_eq!(db.task(task.id).0, "reported");
    assert!(db.notes(&task.session_id).is_empty());
    assert!(db.records(task.id, "task.report_unfinished").is_empty());
    let _ = std::fs::remove_dir_all(&root);
}
