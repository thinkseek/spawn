#![cfg(test)]

//! Contract matrices for report file hygiene, turn-end readiness, unfinished notes, redaction, and contracted-prose refusal.

use serde_json::json;
use spawn_core::bridge::{MAY_HAVE_TYPED, PANE_NOT_READY};
use spawn_core::command::{CommandAction, Outcome};
use spawn_core::event::{EventKind, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, ExecutionId, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
use spawn_core::port::{CommandQueue, EventLog};

use super::super::REPORT;
use super::super::prompts::report_contract;
use super::super::reports::{
    ReportStatus, delivery_mark, inspect_report, mark_delivery, put_aside, report_due,
    report_status,
};
use super::super::unfinished_note::note_retry;
use super::super::waits::{NOT_READY_FREE, NOT_READY_RETRY_MS, Waits};
use super::{
    Db, NOW, bare, collect, delivered_task, held, marked_workspace, note_sent, orders, task,
    temp_bare_source, work, worker,
};
use crate::dispatch::Order;

const TEMPLATE: &str = "## Outcome\n\ndone: ok.\n\n## What changed\n\nOne.\n\n**Results.** PENDING_RESULTS\n\n## Open issues\n\nPENDING_ISSUES\n";
const FINISHED: &str =
    "## Outcome\ndone\n## What changed\nweb/public/sw.js rewritten\n## Open issues\nnone\n";

fn set_mtime(path: &std::path::Path, at: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

#[test]
fn report_file_timestamps_symlink_fifo_safety_and_turn_readiness_contract() {
    // 1. Report timestamps, status variants, clock skew, idempotent mark, symlink/FIFO refusal
    let (root, ws, order) = marked_workspace("files");
    let report = ws.join(REPORT);
    let mark = ws.join(delivery_mark(&order.key).as_path());
    let now = std::time::SystemTime::now();
    set_mtime(&mark, now);
    set_mtime(&report, now - std::time::Duration::from_secs(10));
    assert_eq!(
        (
            inspect_report(&ws, &order.key).into_text(),
            report_status(&ws, &order.key)
        ),
        (None, ReportStatus::OlderThanDelivery)
    );
    set_mtime(&report, now + std::time::Duration::from_secs(10));
    assert_eq!(
        (
            inspect_report(&ws, &order.key).into_text().as_deref(),
            report_status(&ws, &order.key)
        ),
        (Some("## Outcome\ndone"), ReportStatus::Collectible)
    );
    std::fs::write(&report, "  \n").unwrap();
    set_mtime(&report, now + std::time::Duration::from_secs(10));
    assert_eq!(report_status(&ws, &order.key), ReportStatus::Empty);
    std::fs::write(&report, "## Outcome\nIn progress (draft)").unwrap();
    set_mtime(&report, now + std::time::Duration::from_secs(10));
    assert_eq!(report_status(&ws, &order.key), ReportStatus::Draft);
    assert!(inspect_report(&ws, &order.key).into_text().is_some());
    std::fs::remove_file(&report).unwrap();
    assert_eq!(report_status(&ws, &order.key), ReportStatus::Absent);

    // Host clock behind DB; re-marking keeps first mark; absent mark still collectible; unmounted no-op
    let host = now - std::time::Duration::from_hours(24);
    std::fs::write(&report, "## Outcome\ndone").unwrap();
    set_mtime(&mark, host);
    set_mtime(&report, host + std::time::Duration::from_secs(5));
    assert!(inspect_report(&ws, &order.key).into_text().is_some());
    mark_delivery(&bare(&root), &order).unwrap();
    assert_eq!(std::fs::metadata(&mark).unwrap().modified().unwrap(), host);
    std::fs::remove_file(&mark).unwrap();
    assert!(inspect_report(&ws, &order.key).into_text().is_some());
    mark_delivery(
        &bare(&root),
        &Order {
            agent_id: "agent_unmounted".into(),
            ..order.clone()
        },
    )
    .unwrap();
    assert!(!root.join("agent_unmounted").exists());

    // Symlink report, FIFO report, symlinked marks dir, symlinked reports archive dir
    let secret = root.join("secret.txt");
    std::fs::write(&secret, "owner only\n").unwrap();
    std::fs::remove_file(&report).unwrap();
    std::os::unix::fs::symlink(&secret, &report).unwrap();
    assert_eq!(
        (
            inspect_report(&ws, &order.key).into_text(),
            report_status(&ws, &order.key)
        ),
        (None, ReportStatus::Unreadable)
    );
    std::fs::remove_file(&report).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&report)
            .status()
            .unwrap()
            .success()
    );
    let t0 = std::time::Instant::now();
    assert_eq!(inspect_report(&ws, &order.key).into_text(), None);
    assert!(t0.elapsed() < std::time::Duration::from_secs(1));
    std::fs::remove_file(&report).unwrap();

    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::remove_dir_all(ws.join(".spawn/deliveries")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join(".spawn/deliveries")).unwrap();
    assert!(
        mark_delivery(&bare(&root), &order).is_err()
            && std::fs::read_dir(&outside).unwrap().count() == 0
    );
    std::fs::write(&report, "## Outcome\ndone").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join(".spawn/reports")).unwrap();
    put_aside(&ws, 4);
    assert!(!report.exists() && std::fs::read_dir(&outside).unwrap().count() == 0);
    assert!(report_contract().starts_with(
        "When the task is finished, or you cannot go on, write `.spawn/report.md` at the root"
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn turn_end_readiness_and_blocked_worker_contract() {
    // 2. Turn-end readiness blockers & blocked-worker revision vs closed-task delivery
    let t7 = task(7, TaskState::Delivered, "ephemeral");
    let mut f = worker(true, true);
    f.turn_ended = false;
    f.checkpoint = Some("c0".into());
    assert_eq!(
        (f.turn_stopped_idle(), f.report_blocker(), f.report_due()),
        (true, Some("turn has not ended in the transcript"), false)
    );
    assert!(report_due(&t7, std::slice::from_ref(&f)).is_none());

    f.turn_ended = true;
    f.checkpoint = Some("c1".into());
    f.evidence_seq = Some(8);
    assert_eq!(
        report_due(&t7, std::slice::from_ref(&f))
            .unwrap()
            .checkpoint
            .as_deref(),
        Some("c1")
    );
    let mut busy = f.clone();
    busy.observation = Some(Observation::basic(
        SemanticState::Working,
        None,
        SessionSeq(9),
        Confidence::new(0.9).unwrap(),
        "rules",
    ));
    assert_eq!(
        busy.report_blocker(),
        Some("latest observation is not stopped at a prompt")
    );
    let mut model_stale = f.clone();
    model_stale.observation.as_mut().unwrap().fingerprint = Some("asked".into());
    assert_eq!(
        model_stale.report_blocker(),
        Some("observation is stale and model-judged")
    );
    let mut open = f.clone();
    open.command_state = crate::dispatch::DispatchCommandState::Open;
    assert_eq!(open.report_blocker(), Some("command in flight"));
    let mut gone = f.clone();
    gone.live = false;
    assert_eq!(gone.report_blocker(), Some("worker not live"));
    let mut unobs = f.clone();
    unobs.observation = None;
    assert_eq!(unobs.report_blocker(), Some("no observation"));
    let mut no_cp = f;
    no_cp.checkpoint = None;
    assert_eq!(
        report_due(&t7, &[no_cp]).map(|x| x.checkpoint.clone()),
        Some(None)
    );

    // Blocked worker gets revision or new work after prior task closed, not new work while prior open
    let mut blk = worker(true, true);
    blk.observation.as_mut().unwrap().state = SemanticState::Blocked;
    blk.last_delivery = Some("deliver-7-1".into());
    assert!(matches!(
        orders(
            &work(vec![task(7, TaskState::Revise, "resident")]),
            &[blk.clone()]
        )[0]
        .action,
        CommandAction::Input { .. }
    ));
    assert!(
        orders(
            &work(vec![
                task(7, TaskState::Revise, "resident"),
                task(8, TaskState::Assigned, "resident")
            ]),
            &[blk.clone()]
        )
        .iter()
        .all(|o| o.task != Some(8))
    );
    assert_eq!(
        orders(
            &work(vec![
                task(7, TaskState::Landed, "resident"),
                task(8, TaskState::Assigned, "resident")
            ]),
            &[blk.clone()]
        )[0]
        .task,
        Some(8)
    );
    assert_eq!(
        orders(
            &work(vec![task(8, TaskState::Assigned, "resident")]),
            &[blk]
        )[0]
        .task,
        Some(8)
    );
    assert!(
        matches!(&orders(&work(vec![task(4, TaskState::Assigned, "resident")]), &[])[0].action, CommandAction::Start { prompt, .. } if prompt.contains("Owns spawn-core") && prompt.contains("brief 4"))
    );
}

#[test]
fn end_to_end_turn_end_lifecycle_and_contracted_prose_refusal_contract() {
    // 1. Full store + dispatcher step lifecycle: start -> finish -> delivered -> ready screen waits -> checkpoint + turn.stopped -> reported once
    let db = Db::new("report_lifecycle");
    let root = std::env::temp_dir().join(format!("spawn-rl-{}-{}", std::process::id(), db.schema));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let src = temp_bare_source(&root);
    let mission = db
        .store
        .mission_add("Lifecycle", &json!([src.to_string_lossy()]), "human")
        .unwrap();
    let tid = db
        .store
        .task_assign(mission, "ephemeral", "lifecycle", "brief", "default")
        .unwrap();
    let step_once = || {
        crate::dispatch::step(
            &db.store,
            false,
            "spawn",
            Some(&root),
            &crate::disk::Monitor::new(None),
            &crate::dispatch::Bounds::default(),
            Waits::default(),
        )
        .unwrap()
        .0
    };

    assert!(
        step_once()
            .iter()
            .any(|l| l.contains(&format!("deliver-{tid}-0")))
    );
    let claimed = db
        .store
        .claim("rl-test", std::time::Duration::from_mins(1))
        .unwrap()
        .unwrap();
    assert_eq!(claimed.action["type"], "start");
    db.store.finish(&claimed, &Outcome::Succeeded).unwrap();
    assert!(
        step_once()
            .iter()
            .any(|l| l.contains(&format!("task #{tid} delivered")))
    );
    assert_eq!(db.task(tid).0, "delivered");

    let row = db
        .client()
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&tid],
        )
        .unwrap();
    let (agent, session): (String, String) = (row.get(0), row.get(1));
    let ws = root.join(&agent);
    std::fs::create_dir_all(ws.join(".spawn")).unwrap();
    std::fs::write(ws.join(REPORT), "## Outcome\ndone\n").unwrap();

    let append_fact = |src: &str, kind: &serde_json::Value| -> u64 {
        db.client().query_one(
            "insert into spawn_events (agent_id, session_id, execution_id, source, kind, session_seq, recorded_at_ms) values ($1, $2, 'exec_rl', $3, $4, (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = $2), spawn_now_ms()) returning session_seq",
            &[&agent, &session, &src, &kind],
        ).unwrap().get::<_, i64>(0).cast_unsigned()
    };
    let seq = append_fact(
        "bridge",
        &json!({"name": "execution.started", "detail": {"engine": "claude", "workspace": ws, "command_id": claimed.command_id.0}}),
    );
    let mut idle = Observation::basic(
        SemanticState::Waiting,
        None,
        SessionSeq(seq),
        Confidence::new(0.9).unwrap(),
        "rules",
    );
    idle.ambiguity = Some(Ambiguity::TurnStoppedIdle);
    db.store
        .append(NewEvent {
            agent_id: AgentId::new(agent.clone()).unwrap(),
            session_id: SessionId::new(session.clone()).unwrap(),
            execution_id: Some(ExecutionId::new("exec_rl").unwrap()),
            source: Source::Observer,
            source_event_id: Some("rl-idle".into()),
            kind: EventKind::ObservationRecorded { observation: idle },
        })
        .unwrap();
    assert!(
        !step_once().iter().any(|l| l.contains("reported"))
            && db.task(tid).0 == "delivered"
            && ws.join(REPORT).is_file()
    );
    finish_turn_end_lifecycle(&db, &root, tid, &agent, &session);
    let _ = std::fs::remove_dir_all(&root);
}

fn finish_turn_end_lifecycle(
    db: &Db,
    root: &std::path::Path,
    tid: i64,
    agent: &str,
    session: &str,
) {
    let ws = root.join(agent);
    let step_once = || {
        crate::dispatch::step(
            &db.store,
            false,
            "spawn",
            Some(root),
            &crate::disk::Monitor::new(None),
            &crate::dispatch::Bounds::default(),
            Waits::default(),
        )
        .unwrap()
        .0
    };
    let append_fact = |src: &str, kind: &serde_json::Value| {
        db.client().query_one(
            "insert into spawn_events (agent_id, session_id, execution_id, source, kind, session_seq, recorded_at_ms) values ($1, $2, 'exec_rl', $3, $4, (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = $2), spawn_now_ms()) returning session_seq",
            &[&agent, &session, &src, &kind],
        ).unwrap();
    };
    let cp = "0123456789abcdef0123456789abcdef01234567";
    append_fact(
        "bridge",
        &json!({"name": "artifact.committed", "detail": {"reason": "turn_stopped", "artifact": {"project": "missions", "branch": agent, "commit": cp}}}),
    );
    append_fact(
        "claude",
        &json!({"name": "turn.stopped", "detail": {"input_tokens": null, "output_tokens": null}}),
    );
    assert!(
        step_once()
            .iter()
            .any(|l| l == &format!("deliver: task #{tid} reported"))
    );
    assert_eq!(
        (
            db.task(tid).0.as_str(),
            !ws.join(REPORT).exists(),
            ws.join(format!(".spawn/reports/task-{tid}.md")).is_file(),
            db.records(tid, "task.reported")[0]["commit"].as_str()
        ),
        ("reported", true, true, Some(cp))
    );
    for _ in 0..2 {
        step_once();
    }
    assert_eq!(db.client().query_one("select count(*) from spawn_commands where principal = 'spawn-dispatch' and idempotency_key like 'deliver-%'", &[]).unwrap().get::<_, i64>(0), 1);
}

#[test]
fn contracted_prose_refusal_and_pending_prose_contract() {
    // 2. Contracted task refuses prose once; brief-only takes finished prose & prose mentioning "pending"
    let db2 = Db::new("contracted_prose");
    let (mut ct, mut cf, croot) = delivered_task(&db2, "contracted");
    ct.contract = Some(held(ct.id, None));
    std::fs::write(croot.join(&ct.agent_id).join(REPORT), FINISHED).unwrap();
    assert!(collect(&db2, &ct, &cf, &croot)[0].contains("handoff not taken"));
    assert_eq!(db2.task(ct.id), ("delivered".into(), None));
    let notes = db2.notes(&ct.session_id);
    assert!(
        notes.len() == 1
            && notes[0]
                .1
                .starts_with(&format!("handoff-refused-{}-", ct.id))
            && notes[0].2.contains(".spawn/handoff.json")
    );
    cf.dispatched = vec![note_sent(&notes[0].1, NOW - 1_000, None)];
    assert!(collect(&db2, &ct, &cf, &croot).is_empty() && db2.notes(&ct.session_id).len() == 1);
    let _ = std::fs::remove_dir_all(&croot);

    let (bt, bf, broot) = delivered_task(&db2, "brief");
    std::fs::write(broot.join(&bt.agent_id).join(REPORT), "## Outcome\ndone: pending payout settled.\n## What changed\n- a.rs\n## Open issues\nnone\n").unwrap();
    assert_eq!(
        collect(&db2, &bt, &bf, &broot),
        [format!("deliver: task #{} reported", bt.id)]
    );
    assert!(db2.task(bt.id).0 == "reported" && db2.notes(&bt.session_id).is_empty());
    let _ = std::fs::remove_dir_all(&broot);
}

#[test]
fn unfinished_note_retry_dedup_and_credential_masking_contract() {
    // 1. note_retry state machine (not-ready wait, typed once, MAY_HAVE_TYPED, spent, other hash)
    let key = "report-unfinished-7-0-00000000000000ab";
    let refused = format!("pane state Busy {PANE_NOT_READY}");
    let mut f = worker(true, true);
    assert_eq!(note_retry(key, &f, &Waits::default(), 0), None);
    f.dispatched = vec![note_sent(key, 1_000, Some(&refused))];
    assert_eq!(
        note_retry(key, &f, &Waits::default(), 1_000 + NOT_READY_RETRY_MS - 1),
        None
    );
    assert_eq!(
        note_retry(key, &f, &Waits::default(), 1_000 + NOT_READY_RETRY_MS).as_deref(),
        Some("report-unfinished-7-0-00000000000000ab-retry-1")
    );
    f.dispatched = vec![note_sent(key, 1_000, None)];
    assert_eq!(note_retry(key, &f, &Waits::default(), i64::MAX / 2), None);
    f.dispatched = vec![note_sent(key, 1_000, Some(&format!("x {MAY_HAVE_TYPED}")))];
    assert_eq!(note_retry(key, &f, &Waits::default(), i64::MAX / 2), None);
    f.dispatched = (0..=NOT_READY_FREE)
        .map(|n| {
            note_sent(
                &if n == 0 {
                    key.into()
                } else {
                    format!("{key}-retry-{n}")
                },
                1_000,
                Some(&refused),
            )
        })
        .collect();
    assert_eq!(note_retry(key, &f, &Waits::default(), i64::MAX / 2), None);

    // 2. Template refused once, unchanged dedup, new draft gets new note, finished replaces & reports
    let db = Db::new("unfinished_flow");
    let (t, mut facts, root) = delivered_task(&db, "tpl");
    let rp = root.join(&t.agent_id).join(REPORT);
    std::fs::write(&rp, TEMPLATE).unwrap();
    assert!(collect(&db, &t, &facts, &root)[0].contains("report not taken, unfinished"));
    let n1 = db.notes(&t.session_id);
    assert!(
        n1.len() == 1
            && n1[0].2.contains("PENDING_RESULTS")
            && db.records(t.id, "task.report_unfinished").len() == 1
    );
    facts.dispatched = vec![note_sent(&n1[0].1, NOW - 1_000, None)];
    std::fs::write(&rp, TEMPLATE).unwrap();
    assert!(collect(&db, &t, &facts, &root).is_empty());
    facts.dispatched.clear();
    assert!(collect(&db, &t, &facts, &root).is_empty());

    std::fs::write(
        &rp,
        "## Outcome\nIn progress (draft)\n\n## What changed\n- x.rs\n\n### Results\n(pending)\n",
    )
    .unwrap();
    assert_eq!(collect(&db, &t, &facts, &root).len(), 1);
    let n2 = db.notes(&t.session_id);
    assert!(n2.len() == 2 && n2[0].1 != n2[1].1 && n2[1].2.contains("(pending)"));
    facts.dispatched = vec![note_sent(&n2[1].1, NOW - 1_000, None)];

    let done = TEMPLATE
        .replace("PENDING_RESULTS", "812 passed")
        .replace("PENDING_ISSUES", "none");
    std::fs::write(&rp, &done).unwrap();
    assert_eq!(
        collect(&db, &t, &facts, &root),
        [format!("deliver: task #{} reported", t.id)]
    );
    assert_eq!(
        (
            db.task(t.id).0.as_str(),
            !rp.exists(),
            db.notes(&t.session_id).len()
        ),
        ("reported", true, 2)
    );
    let _ = std::fs::remove_dir_all(&root);

    // 3. Credentials in report are stored masked in task row & control record
    let (mt, mf, mroot) = delivered_task(&db, "masked");
    let (tok, pw) = (
        "ghp_171madeup0123456789abcdefghijklmnopq",
        "hunter171hunter171",
    );
    std::fs::write(mroot.join(&mt.agent_id).join(REPORT), format!("## Outcome\ndone; Bearer {tok} PGPASSWORD={pw}\n## What changed\nx\n## Open issues\nnone\n")).unwrap();
    collect(&db, &mt, &mf, &mroot);
    let (state, text) = db.task(mt.id);
    let rec = db.records(mt.id, "task.reported")[0]["report"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(state, "reported");
    for s in [text.unwrap(), rec] {
        assert!(s.contains("[redacted]") && !s.contains(tok) && !s.contains(pw));
    }
    let _ = std::fs::remove_dir_all(&mroot);
}

#[test]
fn moved_and_retry_delivery_marks_use_the_base_key() {
    let (root, ws, order) = marked_workspace("moved-mark");
    let base = ws.join(delivery_mark("deliver-4-0").as_path());
    for key in [
        "deliver-4-0-moved-90",
        "deliver-4-0-retry-2-moved-91",
        "deliver-4-0-moved-90-retry-3",
    ] {
        let _ = std::fs::remove_file(&base);
        mark_delivery(
            &bare(&root),
            &Order {
                key: key.into(),
                ..order.clone()
            },
        )
        .unwrap();
        assert!(base.is_file(), "{key} must create the base mark");
        assert!(
            !ws.join(delivery_mark(key).as_path()).exists(),
            "{key} must not create a suffixed mark"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
