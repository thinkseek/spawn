//! Consolidated masking contract matrix (objectives 170 & 171): free text written by SQL
//! functions and control records (`mission.*`, `task.*`, `resident.proposed`, `source.held`,
//! `deploy.finished`, `alert.fired`) is stored masked, stays within char/byte limits, and
//! preserves structured keys.

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, store};

const TOKEN: &str = "ghp_171madeup0123456789abcdefghijklmnopq";
const PASSWORD: &str = "hunter171hunter171";

fn secret() -> String {
    format!("curl -H 'Authorization: Bearer {TOKEN}' and PGPASSWORD={PASSWORD} psql")
}

fn last_record(client: &mut Client, kind: &str) -> Value {
    client
        .query_one(
            "select kind -> 'detail' -> 'record' from spawn_events \
             where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = $1 \
             order by id desc limit 1",
            &[&kind],
        )
        .expect("record")
        .get(0)
}

fn assert_clean(what: &str, text: &str) {
    assert!(text.contains("[redacted]"), "{what}: {text}");
    assert!(
        !text.contains(TOKEN) && !text.contains(PASSWORD),
        "{what}: {text}"
    );
}

fn text_of(client: &mut Client, sql: &str, id: i64) -> String {
    client
        .query_one(sql, &[&id])
        .expect("row")
        .get::<_, Option<String>>(0)
        .unwrap_or_default()
}

#[test]
fn mission_task_charter_and_reason_limits_are_stored_masked() {
    let (store, schema) = store("text_masked_matrix");
    let mut client = admin(&schema);

    let mission = store
        .mission_add(&format!("m: {}", secret()), &json!([]), "human")
        .unwrap();
    assert_clean(
        "mission record",
        last_record(&mut client, "mission.added")["text"]
            .as_str()
            .unwrap(),
    );
    assert_clean(
        "mission row",
        &text_of(
            &mut client,
            "select text from mission_missions where id = $1",
            mission,
        ),
    );

    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "w",
            &format!("b: {}", secret()),
            "default",
        )
        .unwrap();
    assert_clean(
        "brief record",
        last_record(&mut client, "task.assigned")["brief"]
            .as_str()
            .unwrap(),
    );
    assert_clean(
        "brief row",
        &text_of(
            &mut client,
            "select brief from mission_tasks where id = $1",
            task,
        ),
    );

    store.task_delivered(task, 1).unwrap();
    assert!(
        store
            .task_reported(task, &format!("## Outcome\n{}", secret()))
            .unwrap()
    );
    assert_clean(
        "report record",
        last_record(&mut client, "task.reported")["report"]
            .as_str()
            .unwrap(),
    );
    assert_clean(
        "report row",
        &text_of(
            &mut client,
            "select report from mission_tasks where id = $1",
            task,
        ),
    );

    store
        .task_review(task, false, &format!("redo: {}", secret()), None)
        .unwrap();
    assert_clean(
        "review record",
        last_record(&mut client, "task.reviewed")["note"]
            .as_str()
            .unwrap(),
    );
    assert_clean(
        "review row",
        &text_of(
            &mut client,
            "select review_note from mission_tasks where id = $1",
            task,
        ),
    );
    assert_eq!(
        text_of(
            &mut client,
            "select state from mission_tasks where id = $1",
            task
        ),
        "revise"
    );

    assert_reason_limits_and_closing_masked(&store, &mut client, mission);
}

fn assert_reason_limits_and_closing_masked(
    store: &PostgresStore,
    client: &mut Client,
    mission: i64,
) {
    store
        .resident_propose("core", &format!("charter: {}", secret()))
        .unwrap();
    assert_clean(
        "charter record",
        last_record(client, "resident.proposed")["charter"]
            .as_str()
            .unwrap(),
    );
    let charter: String = client
        .query_one(
            "select charter from mission_residents where name = 'core'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_clean("charter row", &charter);

    // Char-limit reasons (pause/hold/deploy = 500 chars) and byte-limit restart (2000 bytes).
    let reason_500 = format!("{} PWD=x", "é".repeat(494));
    assert_eq!(reason_500.chars().count(), 500);
    store.mission_pause(mission, Some(&reason_500)).unwrap();
    let paused = last_record(client, "mission.paused")["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(paused.chars().count() <= 500 && !paused.contains("PWD=x") && paused.starts_with("éé"));

    let source = "/tmp/text-masked.git";
    let held_m = store
        .mission_add("Held", &json!([source]), "human")
        .unwrap();
    let lock = store.source_hold_lock(source).unwrap();
    store
        .source_hold(source, &"a".repeat(40), 600, Some(&reason_500))
        .unwrap();
    drop(lock);
    let held = last_record(client, "source.held")["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(held.chars().count() <= 500 && !held.contains("PWD=x"));

    store
        .mission_pause(held_m, Some(&format!("hold: {}", secret())))
        .unwrap();
    assert_clean(
        "short pause",
        last_record(client, "mission.paused")["reason"]
            .as_str()
            .unwrap(),
    );
    store
        .mission_close(mission, "done", &format!("over: {}", secret()))
        .unwrap();
    assert_clean(
        "closing summary",
        last_record(client, "mission.closed")["summary"]
            .as_str()
            .unwrap(),
    );

    let t2 = store
        .task_assign(held_m, "ephemeral", "r", "Do it.", "default")
        .unwrap();
    store.task_delivered(t2, 1).unwrap();
    let reason_2000 = format!("{} PWD=x", "é".repeat(997));
    assert_eq!(reason_2000.len(), 2000);
    store.task_restart(t2, Some(&reason_2000)).unwrap();
    let restarted = last_record(client, "task.restarted")["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(restarted.len() <= 2000 && !restarted.contains("PWD=x"));
}

#[test]
fn control_records_mask_free_text_and_preserve_structured_keys() {
    let (store, schema) = store("control_mask_matrix");
    let mut client = admin(&schema);

    let mission = store
        .mission_add("Masked", &json!(["/tmp/masked.git"]), "human")
        .unwrap();
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
        .unwrap();
    let mk_reported = |name: &str| {
        let t = store
            .task_assign(mission, "ephemeral", name, "brief", "default")
            .unwrap();
        store.task_delivered(t, 1).unwrap();
        assert!(store.task_reported(t, "done").unwrap());
        t
    };

    // Gate rejection: free text masked, structured keys preserved.
    let t_rej = mk_reported("w1");
    let (base, cand) = ("b".repeat(40), "c".repeat(40));
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t_rej, "revision": 0, "verdict": "rejected",
            "base": base, "candidate": cand, "judging": "0123456789abcdef0123456789abcdef",
            "log": format!("| {}\n| stage gate rejected 400ms regression", secret()),
            "note": format!("092.sh printed {TOKEN}"),
            "reason": format!("regression (PGPASSWORD={PASSWORD})"),
            "failed": [format!("092.sh: PGPASSWORD={PASSWORD}")],
        }))
        .unwrap();
    let rec = last_record(&mut client, "task.gated");
    for f in ["log", "note", "reason"] {
        assert_clean(f, rec[f].as_str().unwrap());
    }
    assert_clean("failed[0]", rec["failed"][0].as_str().unwrap());
    assert!(
        rec["log"]
            .as_str()
            .unwrap()
            .contains("| stage gate rejected 400ms regression")
    );
    assert_eq!(
        (&rec["verdict"], &rec["base"], &rec["candidate"]),
        (&json!("rejected"), &json!(base), &json!(cand))
    );
    let row = client
        .query_one(
            "select state, review_note, gate_log from mission_tasks where id = $1",
            &[&t_rej],
        )
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "revise");
    assert_clean("row review_note", &row.get::<_, Option<String>>(1).unwrap());
    if let Some(log) = row.get::<_, Option<String>>(2) {
        assert!(!log.contains(TOKEN) && !log.contains(PASSWORD));
    }

    // Host fault: fact keys preserved, DB URL password & fact reason masked.
    let t_hf = mk_reported("w2");
    store.integrator_record(&json!({
        "type": "task.gated", "id": t_hf, "revision": 0, "verdict": "host_fault",
        "base": "b0", "scenarios": 0,
        "reason": format!("host fault: postgres://spawn:{PASSWORD}@db/spawn refused"),
        "evidence": "sandbox_never_started", "backoff_ms": 300_000, "host_faults": 1, "escalate": false,
        "fact": {"on": "sandbox", "scenario": "092.sh", "runs": "never started",
                 "tree": "candidate", "reason": format!("printed {TOKEN}")},
    })).unwrap();
    let hf = last_record(&mut client, "task.gated");
    assert_eq!(
        (
            &hf["fact"]["on"],
            &hf["fact"]["scenario"],
            &hf["fact"]["tree"]
        ),
        (&json!("sandbox"), &json!("092.sh"), &json!("candidate"))
    );
    let hf_reason = hf["reason"].as_str().unwrap();
    assert!(hf_reason.contains("postgres://spawn:") && !hf_reason.contains(PASSWORD));
    assert_clean("fact.reason", hf["fact"]["reason"].as_str().unwrap());

    // Deploy 500-char reason masked within limit; alert masked and cleared by key.
    let reason = format!("{} PWD=x", "d".repeat(494));
    store.deploy_record(&json!({"type": "deploy.finished", "ok": false, "head": "a".repeat(40), "by": "landing", "reason": reason})).unwrap();
    let dep = last_record(&mut client, "deploy.finished");
    assert_eq!(dep["reason"].as_str().unwrap().chars().count(), 500);
    assert!(!dep["reason"].as_str().unwrap().contains("PWD=x"));

    let key = "deploy_failed:landing:1";
    store.alert_record(&json!({"type": "alert.fired", "key": key, "kind": "deploy_failed", "subject": "deploy",
        "text": format!("failed: {}", secret()), "evidence": {"output": format!("Bearer {TOKEN}")}, "notice": false})).unwrap();
    let fired = last_record(&mut client, "alert.fired");
    assert_clean("alert.text", fired["text"].as_str().unwrap());
    assert_clean(
        "alert.evidence",
        fired["evidence"]["output"].as_str().unwrap(),
    );
    store.alert_record(&json!({"type": "alert.cleared", "key": key, "kind": "deploy_failed", "subject": "deploy"})).unwrap();
    let state: String = client
        .query_one("select state from spawn_alerts where key = $1", &[&key])
        .unwrap()
        .get(0);
    assert_ne!(state, "open");
}
