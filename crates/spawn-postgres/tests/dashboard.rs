//! Consolidated dashboard, home-liveness, serve-watermark, attention-triage, human-input/key/resume,
//! master-message, and human-intents contract matrix (objectives 049/051, #91, #620).

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, IdempotencyKey, SessionId, WorkspaceId};
use spawn_core::port::EventLog;
use spawn_postgres::{MasterMessageMode, PostgresStore, TriageMark, TriageSet, TriageTo};

mod common;
use common::{admin, as_login, login_store, store};

#[test]
fn dashboard_fleet_board_health_home_liveness_parity_and_serve_watermark() {
    let (store, schema) = store("dash_board_liveness");
    let mut db = admin(&schema);

    // Serve watermark starts at 0 and advances per part.
    let w0 = store.serve_watermark().unwrap();
    let m = store
        .mission_add("Dash", &json!(["/tmp/dash.git"]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "brief", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    let w1 = store.serve_watermark().unwrap();
    assert!(w1 != w0);

    // Fleet board, fleet_json, label_facts, task_texts, and fleet_health read cleanly.
    assert!(store.fleet_board().unwrap().is_array());
    assert!(store.fleet_json().unwrap().is_array());
    assert!(store.label_facts().unwrap().is_object());
    assert!(store.task_texts(t).unwrap().unwrap().is_object());

    // Home liveness 24h matches fleet_health's generated_at_ms & ladder_24h.liveness under frozen clock.
    let (now_ms, day_ms) = (1_900_000_000_000_i64, 86_400_000_i64);
    db.batch_execute(&format!("create or replace function spawn_now_ms() returns bigint language sql immutable as $$ select {now_ms}::bigint $$")).unwrap();
    for (p, at, k) in [
        ("spawn-liveness", now_ms - 1000, "k1"),
        ("liveness", now_ms - day_ms + 1, "k2"),
        ("spawn-liveness", now_ms - day_ms, "k3"),
    ] {
        db.execute("insert into spawn_commands (principal,idempotency_key,agent_id,session_id,action,created_at_ms) values ($1,$2,'agent_r','session_r','{\"type\":\"stop\"}',$3)", &[&p, &k, &at]).unwrap();
    }
    let reader = login_store(&schema, "spawn_reader");
    let health = reader.fleet_health().unwrap();
    let home = reader.home_liveness_24h().unwrap();
    assert_eq!(
        (home.0, home.1),
        (
            health["generated_at_ms"].as_i64().unwrap(),
            health["ladder_24h"]["liveness"].as_i64().unwrap()
        )
    );
}

#[test]
fn attention_triage_human_input_key_master_message_resume_and_intents() {
    let (owner, schema) = store("dash_human_matrix");
    let mut db = admin(&schema);
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let sup = login_store(&schema, "spawn_supervisor");

    assert_attention_triage(&human, &reader, &sup);
    assert_alert_resolve(&owner, &human, &reader, &sup);

    // Human input & key SQL boundary (`spawn_human_input`, `spawn_human_key`) enforce human login & idempotency.
    let (ag, ss) = ("agent_supervisor", "session_supervisor");
    let append_ev = |src: Source, key: &str, kind: EventKind| {
        owner
            .append(NewEvent {
                agent_id: AgentId::new(ag).unwrap(),
                session_id: SessionId::new(ss).unwrap(),
                execution_id: matches!(src, Source::Bridge)
                    .then(|| ExecutionId::new("exec_master").unwrap()),
                source: src,
                source_event_id: Some(key.into()),
                kind,
            })
            .unwrap();
    };
    append_ev(
        Source::Bridge,
        "m-start",
        EventKind::ExecutionStarted {
            engine: ENGINE.into(),
            workspace: WorkspaceId::new("1:/ws/1").unwrap(),
            command_id: CommandId(1),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: None,
        },
    );
    let mut h_sql = as_login(&schema, "spawn_human");
    let in_id: i64 = h_sql
        .query_one(
            "select spawn_human_input($1,$2,$3)",
            &[&ss, &"hi-k1", &"hello"],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        h_sql
            .query_one(
                "select spawn_human_input($1,$2,$3)",
                &[&ss, &"hi-k1", &"hello"]
            )
            .unwrap()
            .get::<_, i64>(0),
        in_id
    );
    let key_id: i64 = h_sql
        .query_one(
            "select spawn_human_key($1,$2,$3)",
            &[&ss, &"hk-k1", &"enter"],
        )
        .unwrap()
        .get(0);
    assert!(key_id > in_id);
    assert!(
        as_login(&schema, "spawn_reader")
            .query_one("select spawn_human_input($1,$2,$3)", &[&ss, &"hi-r", &"no"])
            .is_err()
    );

    // Master message (`human_master_message`) idempotency on running & ended supervisor session.
    let mk = IdempotencyKey::new("master-1").unwrap();
    let m1 = human
        .human_master_message(&mk, "check status", MasterMessageMode::Auto)
        .unwrap();
    let m2 = human
        .human_master_message(&mk, "check status", MasterMessageMode::Auto)
        .unwrap();
    assert!(
        matches!((m1, m2), (spawn_postgres::HumanMaster::Submitted(v1), spawn_postgres::HumanMaster::Submitted(v2)) if v1["command_id"] == v2["command_id"] && v1["replayed"] == false && v2["replayed"] == true)
    );
    assert_master_steer(&human, &mut db);
    append_ev(
        Source::Claude,
        "nat-1",
        EventKind::NativeSessionStarted {
            engine: ENGINE.into(),
            native_session_id: "n1".into(),
            transcript_path: None,
            engine_version: None,
        },
    );
    append_ev(
        Source::Bridge,
        "m-end",
        EventKind::ExecutionEnded {
            cause: EndCause::Stopped,
            exit_code: Some(0),
            signal: None,
            evidence: None,
        },
    );
    assert!(
        matches!(human.human_master_message(&IdempotencyKey::new("master-wake").unwrap(), "wake", MasterMessageMode::Auto).unwrap(), spawn_postgres::HumanMaster::Submitted(v) if v["woke"] == true)
    );

    assert_halted_resume_and_intents(&owner, &mut db);
}

fn assert_master_steer(human: &PostgresStore, db: &mut Client) {
    // Steer mode on a live supervisor session submits escape first, then input tagged `master:steer` + `master-steer:<id>`.
    let sk = IdempotencyKey::new("master-steer-1").unwrap();
    let steer_res = human
        .human_master_message(&sk, "steer now", MasterMessageMode::Steer)
        .unwrap();
    let spawn_postgres::HumanMaster::Submitted(sv) = steer_res else {
        panic!("expected Submitted for steer mode");
    };
    let steer_id = sv["steer_command_id"]
        .as_i64()
        .expect("steer_command_id on live session");
    let input_id = sv["command_id"].as_i64().expect("command_id");
    assert_eq!(sv["mode"], "steer");
    assert!(steer_id < input_id);
    let steer_row = db
        .query_one(
            "select principal, idempotency_key, action from spawn_commands where id = $1",
            &[&steer_id],
        )
        .unwrap();
    assert_eq!(steer_row.get::<_, String>(0), "human");
    assert_eq!(steer_row.get::<_, String>(1), "master-steer-1:steer");
    assert_eq!(
        steer_row.get::<_, Value>(2),
        json!({"type": "key", "key": "escape"})
    );
    let input_row = db
        .query_one(
            "select principal, idempotency_key, action from spawn_commands where id = $1",
            &[&input_id],
        )
        .unwrap();
    assert_eq!(input_row.get::<_, String>(0), "human");
    assert_eq!(input_row.get::<_, String>(1), "master-steer-1");
    let input_action = input_row.get::<_, Value>(2);
    assert_eq!(input_action["type"], "input");
    assert_eq!(
        input_action["tags"],
        json!(["master:steer", format!("master-steer:{steer_id}")])
    );
}

fn assert_attention_triage(human: &PostgresStore, reader: &PostgresStore, sup: &PostgresStore) {
    let s = |t: &str, to: TriageTo| TriageSet {
        target: t.into(),
        to,
    };
    let applied = human
        .human_attention_triage(&[
            s("a", TriageTo::Settled {}),
            s("c", TriageTo::Snoozed { for_ms: 3_600_000 }),
        ])
        .unwrap();
    let marks = reader.attention_triage().unwrap().marks;
    assert!(matches!(marks["a"], TriageMark::Settled { .. }));
    assert!(matches!(marks["c"], TriageMark::Snoozed { .. }));
    assert!(
        sup.human_attention_triage(&[s("a", TriageTo::Active {})])
            .is_err()
    );
    human.human_attention_triage(&applied.undo).unwrap();
    assert!(reader.attention_triage().unwrap().marks.is_empty());
}

fn assert_alert_resolve(
    owner: &PostgresStore,
    human: &PostgresStore,
    reader: &PostgresStore,
    sup: &PostgresStore,
) {
    for (key, kind, subject, text) in [
        (
            "drill_failed:101",
            "drill_failed",
            "missions",
            "older drill fail",
        ),
        (
            "drill_failed:102",
            "drill_failed",
            "missions",
            "newer drill fail",
        ),
        ("backup_budget:201", "backup_budget", "r2", "over budget"),
    ] {
        owner
            .alert_record(&json!({
                "type": "alert.fired",
                "key": key,
                "kind": kind,
                "subject": subject,
                "text": text,
                "evidence": {},
                "notice": false,
            }))
            .unwrap();
    }
    // Reader is refused by RBAC; human & supervisor are allowed.
    assert!(
        reader
            .alert_resolve(&["drill_failed:102".into()], None)
            .is_err()
    );
    // Resolving the newest collapsed alert clears older open duplicates of the same kind+subject.
    let res_human = human
        .alert_resolve(&["drill_failed:102".into()], Some("verified fixed"))
        .unwrap();
    assert_eq!(
        res_human["cleared"],
        json!(["drill_failed:101", "drill_failed:102"])
    );
    assert_eq!(res_human["already_cleared"], json!([]));
    assert_eq!(res_human["not_found"], json!([]));

    // Idempotent re-resolve reports already_cleared and flags unknown keys without failing.
    let res_again = human
        .alert_resolve(&["drill_failed:102".into(), "missing:999".into()], None)
        .unwrap();
    assert_eq!(res_again["cleared"], json!([]));
    assert_eq!(res_again["already_cleared"], json!(["drill_failed:102"]));
    assert_eq!(res_again["not_found"], json!(["missing:999"]));

    // Supervisor can resolve operational alerts with verification note; open set drains to 0.
    let res_sup = sup
        .alert_resolve(
            &["backup_budget:201".into()],
            Some("pruned R2 below threshold"),
        )
        .unwrap();
    assert_eq!(res_sup["cleared"], json!(["backup_budget:201"]));
    assert!(
        owner
            .open_alert_rows_of(&["drill_failed", "backup_budget"])
            .unwrap()
            .is_empty()
    );
}

fn assert_halted_resume_and_intents(owner: &PostgresStore, db: &mut Client) {
    // Halted mission board + human resume.
    let m = owner
        .mission_add("HaltMe", &json!(["/tmp/h.git"]), "human")
        .unwrap();
    owner
        .mission_configure(m, Some("/s"), "gate", None, None, &[])
        .unwrap();
    db.query_one(
        "select spawn_control_record($1)",
        &[&json!({"type": "mission.halted", "id": m, "reason": "3 rejections"})],
    )
    .unwrap();
    assert!(!owner.mission_board(50).unwrap()["missions"][0]["halt"].is_null());
    owner.mission_resume(m).unwrap();
    assert!(owner.mission_board(50).unwrap()["missions"][0]["halt"].is_null());

    // Human intents collapse retried failed commands into one intent in interventions_window.
    let add_cmd = |c: &mut Client, k: &str, ok: bool, at_ms: i64| {
        c.execute("insert into spawn_commands (principal,idempotency_key,agent_id,session_id,action,state,succeeded,created_at_ms,finished_at_ms) values ('human',$1,'agent_i','session_i','{\"type\":\"input\",\"text\":\"go\"}','finished',$2,$3,$4)", &[&k, &ok, &at_ms, &(at_ms + 500)]).unwrap();
    };
    add_cmd(db, "int-1", false, 60_000);
    add_cmd(db, "int-2", true, 120_000);
    let win: Value = owner.interventions_window(0, 300_000).unwrap();
    assert_eq!(win["items"].as_array().unwrap().len(), 1);
}

const RETIRED_CONTROL_INDEXES: &[&str] = &[
    "spawn_events_source_push",
    "spawn_events_objective_solved",
    "spawn_events_host_disk",
    "spawn_events_host_envelope",
    "spawn_events_host_storage_bytes",
    "spawn_events_landing",
    "spawn_events_backup",
    "spawn_events_alert",
    "spawn_events_source_moved",
];

const TARGETED_CONTROL_INDEXES: &[&str] = &[
    "spawn_events_host_storage",
    "spawn_events_host_core_lines",
    "spawn_events_admission",
    "spawn_events_control_source_away",
    "spawn_events_gate_room",
    "spawn_events_gate_host_fault",
    "spawn_events_gate_base_disagrees",
];

#[test]
fn fleet_board_incremental_counters_and_consolidated_control_index() {
    let (owner, schema) = store("dash_counters_idx");
    let mut db = admin(&schema);
    let (ag, ss) = (
        AgentId::new("agent_worker_c1").unwrap(),
        SessionId::new("session_worker_c1").unwrap(),
    );
    let events = [
        (
            "e1",
            Source::Bridge,
            EventKind::ExecutionStarted {
                engine: ENGINE.into(),
                workspace: WorkspaceId::new("1:/ws/c1").unwrap(),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        ),
        (
            "t1",
            Source::Claude,
            EventKind::ToolStarted {
                tool_use_id: "tu_1".into(),
                tool_name: "bash".into(),
                summary: None,
                summary_whole: false,
            },
        ),
        (
            "t2",
            Source::Claude,
            EventKind::ToolStarted {
                tool_use_id: "tu_2".into(),
                tool_name: "read".into(),
                summary: None,
                summary_whole: false,
            },
        ),
    ];
    for (key, source, kind) in events {
        owner
            .append(NewEvent {
                agent_id: ag.clone(),
                session_id: ss.clone(),
                execution_id: Some(ExecutionId::new("exec_c1").unwrap()),
                source,
                source_event_id: Some(key.into()),
                kind,
            })
            .unwrap();
    }
    let check_board = || {
        let board = owner.fleet_board().unwrap();
        let row = board
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["session_id"] == "session_worker_c1")
            .expect("session row");
        assert_eq!(row["activity"]["executions"], json!(1));
        assert_eq!(row["activity"]["tool_calls"], json!(2));
        assert_eq!(row["activity"]["event_count"], json!(3));
    };
    check_board();
    db.execute("select spawn_session_fold('session_worker_c1')", &[])
        .unwrap();
    check_board();

    let has_composite: bool = db
        .query_one(
            "select exists (select 1 from pg_indexes where schemaname = current_schema() \
             and indexname = 'spawn_events_control_type_seq')",
            &[],
        )
        .unwrap()
        .get(0);
    let retired_left: i64 = db
        .query_one(
            "select count(*) from pg_indexes where schemaname = current_schema() \
             and indexname = any($1)",
            &[&RETIRED_CONTROL_INDEXES],
        )
        .unwrap()
        .get(0);
    let targeted_present: i64 = db
        .query_one(
            "select count(*) from pg_indexes where schemaname = current_schema() \
             and indexname = any($1)",
            &[&TARGETED_CONTROL_INDEXES],
        )
        .unwrap()
        .get(0);
    assert!(
        has_composite
            && retired_left == 0
            && targeted_present == i64::try_from(TARGETED_CONTROL_INDEXES.len()).unwrap()
    );
}
