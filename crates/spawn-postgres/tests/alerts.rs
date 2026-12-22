//! Alerts PostgreSQL contract matrix: lifecycle folding, verdicts & RBAC,
//! XID8 snapshot holdback & reversed-XID recovery, batched-SQL equivalence,
//! source-away/controller readings, and stale `source.main_red` cleanup.

use postgres::{Client, Transaction};
use serde_json::{Value, json};

mod common;
use common::{admin, schema_url, store};
use spawn_core::event::{EventKind, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, SessionId};
use spawn_core::observation::{Confidence, Observation, SemanticState};
use spawn_core::port::EventLog;
use spawn_postgres::{
    CommittedWatermark, ConnectOptions, PostgresStore, PushRequest, role_url_with_passfile,
};

fn alert(client: &mut Client, key: &str) -> Value {
    client
        .query_opt(
            "select to_jsonb(a) from spawn_alerts a where a.key = $1",
            &[&key],
        )
        .unwrap()
        .map_or(Value::Null, |r| r.get(0))
}

fn fired(key: &str, notice: bool) -> Value {
    json!({"type": "alert.fired", "key": key, "kind": "memory_low", "subject": "host",
        "evidence": {"measured_mb": 1000, "threshold_mb": 4096}, "text": "MemAvailable is 1000 MiB, under 4096", "notice": notice})
}

fn cleared(key: &str) -> Value {
    json!({"type": "alert.cleared", "key": key, "kind": "memory_low", "subject": "host", "evidence": {"measured_mb": 9000}})
}

fn event_ids(val: &Value) -> Vec<i64> {
    val.as_array()
        .unwrap()
        .iter()
        .map(|r| r["event_id"].as_i64().unwrap())
        .collect()
}

fn move_source(store: &PostgresStore, source: &str, from: &str, to: &str) -> i64 {
    let req = store
        .source_push_request(
            source,
            to,
            &format!("refs/spawn-owner/{to}"),
            &PushRequest::default(),
        )
        .unwrap();
    store.integrator_record(&json!({"type": "source.moved", "source": source, "from": from, "to": to, "request": req})).unwrap()
}

fn tx_xid(tx: &mut Transaction<'_>) -> u64 {
    tx.query_one("select pg_current_xact_id()::text", &[])
        .unwrap()
        .get::<_, String>(0)
        .parse()
        .unwrap()
}

fn tx_ctrl(tx: &mut Transaction<'_>, id: i64, text: &str) -> i64 {
    let rec = json!({"type": "mission.added", "id": id, "text": text, "origin": "human"});
    tx.query_one("select spawn_control_record($1)", &[&rec])
        .unwrap()
        .get(0)
}

fn arch_ev(nat: &str) -> Value {
    json!({"name": "archive.failed", "detail": {"native": nat, "reason": "disk"}})
}

#[test]
fn alert_lifecycle_update_judge_refold_and_rbac_contract() {
    let (store, schema) = store("alerts_lifecycle");
    let mut client = admin(&schema);

    let id = store.alert_record(&fired("memory_low:1", false)).unwrap();
    let row = alert(&mut client, "memory_low:1");
    assert_eq!(
        (&row["state"], &row["fired_event_id"]),
        (&json!("open"), &json!(id))
    );
    assert!(store.alert_record(&fired("memory_low:1", false)).is_err());
    assert!(store.alert_record(&cleared("memory_low:missing")).is_err());

    let upd = |k: &str, kind: &str, sub: &str, txt: &str, ev: Value| json!({"type": "alert.updated", "key": k, "kind": kind, "subject": sub, "text": txt, "evidence": ev});
    store
        .alert_record(&upd(
            "memory_low:1",
            "memory_low",
            "host",
            "MemAvailable is 900 MiB",
            json!({"measured_mb": 900}),
        ))
        .unwrap();
    assert_eq!(
        alert(&mut client, "memory_low:1")["evidence"]["measured_mb"],
        900
    );
    for bad in [
        upd("memory_low:1", "other", "host", "x", json!({})),
        upd("memory_low:1", "memory_low", "other", "x", json!({})),
        upd("memory_low:1", "memory_low", "host", "", json!({})),
        upd("unknown:1", "memory_low", "host", "x", json!({})),
    ] {
        assert!(store.alert_record(&bad).is_err());
    }

    let cleared_id = store.alert_record(&cleared("memory_low:1")).unwrap();
    let row = alert(&mut client, "memory_low:1");
    assert_eq!(
        (&row["state"], &row["cleared_event_id"]),
        (&json!("cleared"), &json!(cleared_id))
    );
    assert!(store.alert_record(&cleared("memory_low:1")).is_err());

    // Notice never clears.
    store.alert_record(&fired("task_state:7:10", true)).unwrap();
    assert_eq!(alert(&mut client, "task_state:7:10")["state"], "notice");
    assert!(store.alert_record(&cleared("task_state:7:10")).is_err());

    // Verdicts: `false` closes; `right` stays open and counts in needs_judged.
    for (key, verdict, want_st) in [
        ("v:false", "false", "cleared"),
        ("v:right", "right", "open"),
    ] {
        store.alert_record(&fired(key, false)).unwrap();
        store.alert_judge(key, verdict).unwrap();
        let row = alert(&mut client, key);
        assert_eq!(
            (&row["state"], &row["verdict"]),
            (&json!(want_st), &json!(verdict))
        );
        assert!(store.alert_judge(key, "stale").is_err());
    }
    assert_eq!(
        store.needs_judged(0).unwrap(),
        json!({"fired": 3, "judged": 2, "right": 1})
    );

    let dump = |c: &mut Client| -> Value {
        c.query_one(
            "select jsonb_agg(to_jsonb(a) order by a.key) from spawn_alerts a",
            &[],
        )
        .unwrap()
        .get(0)
    };
    let before = dump(&mut client);
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    assert_eq!(before, dump(&mut client));

    assert_supervisor_rbac(&store, &schema);
}

fn assert_supervisor_rbac(store: &PostgresStore, schema: &common::Schema) {
    let mut obs = Observation::basic(
        SemanticState::Unknown,
        None,
        SessionSeq(1),
        Confidence::new(1.0).unwrap(),
        "jev",
    );
    obs.stuck = Some(0.9);
    store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").unwrap(),
            session_id: SessionId::new("session_stuck").unwrap(),
            execution_id: None,
            source: Source::Observer,
            source_event_id: None,
            kind: EventKind::ObservationRecorded { observation: obs },
        })
        .unwrap();
    let stuck_ev = json!({"type": "alert.fired", "key": "agent_stuck:session_stuck:1", "kind": "agent_stuck", "subject": "session_stuck", "evidence": {}, "text": "stuck", "notice": false});
    store.alert_record(&stuck_ev).unwrap();
    let sup_url = role_url_with_passfile(&schema_url(schema), "spawn_supervisor", None).unwrap();
    let sup = PostgresStore::connect_with_options(&sup_url, &ConnectOptions::default()).unwrap();
    assert!(sup.alert_record(&fired("memory_low:3", false)).is_err());
    assert!(
        sup.alert_judge("agent_stuck:session_stuck:1", "false")
            .is_err()
    );
    let alerts = sup.alerts(0).unwrap();
    let stuck = alerts
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "agent_stuck")
        .unwrap();
    assert!(stuck["scored_at_ms"].as_i64().is_some_and(|at| at > 0));
}

#[test]
fn alert_xid8_holdback_reversed_order_and_snapshot_exclusion_contract() {
    let (store, schema) = store("alerts_xid8");
    let baseline = store.committed_watermark().unwrap();

    // 1. In-flight control/archive writers hold back alert_clock, alert_mirror, alert_control, alert_archives.
    let (mut c_a, mut c_b) = (admin(&schema), admin(&schema));
    let mut tx_a = c_a.transaction().unwrap();
    let id_ctrl = tx_ctrl(&mut tx_a, 91, "m91");
    let id_arch_a: i64 = tx_a
        .query_one(
            "select out_id from spawn_append_trusted('agent_a','sess_a',null,'bridge',null,$1)",
            &[&arch_ev("nat_a")],
        )
        .unwrap()
        .get(0);
    let id_arch_b: i64 = c_b
        .query_one(
            "select out_id from spawn_append_trusted('agent_b','sess_b',null,'bridge',null,$1)",
            &[&arch_ev("nat_b")],
        )
        .unwrap()
        .get(0);
    assert!(id_arch_b > id_arch_a && id_arch_a > id_ctrl);
    assert!(store.alert_clock().unwrap().0 < id_ctrl);
    assert!(store.alert_mirror().unwrap()["watermark"].as_i64().unwrap() < id_ctrl);
    assert!(
        store.alert_control(baseline.event_id, 100).unwrap()["records"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.alert_archives(baseline.event_id).unwrap(), json!([]));

    tx_a.commit().unwrap();
    assert_eq!(store.alert_clock().unwrap().0, id_arch_b);
    assert_eq!(
        event_ids(&store.alert_control(baseline.event_id, 100).unwrap()["records"]),
        vec![id_ctrl]
    );
    assert_eq!(
        event_ids(&store.alert_archives(baseline.event_id).unwrap()),
        vec![id_arch_a, id_arch_b]
    );

    assert_reversed_xid_and_exclusion(&store, &schema);
}

fn assert_reversed_xid_and_exclusion(store: &PostgresStore, schema: &common::Schema) {
    let bm = store.committed_watermark().unwrap();
    let (mut cb, mut cc, mut ca) = (admin(schema), admin(schema), admin(schema));
    let (mut txb, mut txc, mut txa) = (
        cb.transaction().unwrap(),
        cc.transaction().unwrap(),
        ca.transaction().unwrap(),
    );
    let xb = tx_xid(&mut txb);
    let xc = tx_xid(&mut txc);
    txc.execute(
        "select pg_advisory_xact_lock(1399957401, hashtext('blk_c'))",
        &[],
    )
    .unwrap();
    let xa = tx_xid(&mut txa);
    assert!(xb < xc && xc < xa);

    let ra = tx_ctrl(&mut txa, 901, "m901");
    let ab: i64 = txb
        .query_one(
            "select out_id from spawn_append_trusted('agent_rb','sess_rb',null,'bridge',null,$1)",
            &[&arch_ev("rev_b")],
        )
        .unwrap()
        .get(0);
    assert!(ra < ab);
    txb.commit().unwrap();

    let (wm1, _) = store.alert_clock_watermark().unwrap();
    assert_eq!(wm1, CommittedWatermark::new(xb, ab));
    let c1 = store.alert_control(bm.event_id, 100).unwrap();
    assert!(c1["records"].as_array().unwrap().is_empty());
    let cur1 = c1["watermark"].as_i64().unwrap();

    txa.commit().unwrap();
    assert_eq!(store.alert_clock_watermark().unwrap().0, wm1);
    txc.commit().unwrap();
    assert!(store.alert_clock_watermark().unwrap().0 > wm1);
    assert_eq!(
        event_ids(&store.alert_control(cur1, 100).unwrap()["records"]),
        vec![ra]
    );

    // Snapshot exclusion skips events already visible in the mirror snapshot.
    let (mut cw, mut cs) = (admin(schema), admin(schema));
    let mut txw = cw.transaction().unwrap();
    let note = json!({"name": "session.noted", "detail": {"text": "open"}});
    let _: i64 = txw
        .query_one(
            "select out_id from spawn_append_trusted('agent_w','sess_w',null,'bridge',null,$1)",
            &[&note],
        )
        .unwrap()
        .get(0);
    let _: i64 = cs
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "mission.added", "id": 962, "text": "m962", "origin": "human"})],
        )
        .unwrap()
        .get(0);
    let mirror = store.alert_mirror().unwrap();
    let (snap, m_wm) = (
        mirror["snapshot"].as_str().unwrap().to_string(),
        mirror["watermark"].as_i64().unwrap(),
    );
    txw.commit().unwrap();
    assert!(
        store
            .alert_control_excluding(m_wm, 100, Some(&snap))
            .unwrap()["records"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn alert_readings_batched_sql_and_stale_source_reds_cleanup_contract() {
    let (store, schema) = store("alerts_readings");
    let mut client = admin(&schema);
    let (src_a, src_b) = ("/data01/stale-red-a", "/data01/stale-red-b");
    let (z, old_main, new_main, other_main) = (
        "0".repeat(40),
        "a".repeat(40),
        "b".repeat(40),
        "c".repeat(40),
    );

    let setup = |name: &str, src: &str, gate: &str, worker: &str, main: &str, report: bool| {
        let m = store.mission_add(name, &json!([src]), "human").unwrap();
        store
            .mission_configure(m, Some(gate), "gate", None, None, &[])
            .unwrap();
        let t = store
            .task_assign(m, "ephemeral", worker, "brief", "default")
            .unwrap();
        if report {
            store.task_delivered(t, 1).unwrap();
            store.task_reported(t, "done").unwrap();
        }
        move_source(&store, src, &z, main);
        (m, t)
    };
    let (m_a, t_a) = setup("m_a", src_a, "/gate/a", "w_a", &old_main, true);
    let (m_b, t_b) = setup("m_b", src_b, "/gate/b", "w_b", &other_main, false);

    assert_eq!(
        store.alert_controllers().unwrap()["missions"],
        json!([{"mission": m_a, "gate": "/gate/a", "source": src_a, "landed": old_main}])
    );

    let away_id = store
        .alert_record(&json!({"type": "alert.fired", "key": "source_away:1:1", "kind": "source_away",
            "subject": format!("mission #{m_a}"), "evidence": {"source": src_a, "present": false}, "text": "missing", "notice": false}))
        .unwrap();
    assert_eq!(store.source_away_news().unwrap()[0]["event_id"], away_id);

    // Batched SQL equivalence.
    let (b_mirror, b_stalls, b_rows) = store.alert_startup().unwrap();
    assert_eq!(
        (&b_mirror["missions"], b_stalls, b_rows),
        (
            &store.alert_mirror().unwrap()["missions"],
            store.alert_task_stall_since().unwrap(),
            store.alert_rows().unwrap()
        )
    );
    assert_eq!(
        store.alert_changes(0).unwrap(),
        (
            store.alert_observations().unwrap(),
            store.alert_failed_commands(0).unwrap()
        )
    );
    let [p_sources, _, p_reds, p_streaks, _] = store.alert_periodic(0, true).unwrap();
    assert_eq!(
        (p_sources, p_reds, p_streaks),
        (
            store.alert_mission_sources().unwrap(),
            store.alert_source_reds().unwrap(),
            store.alert_host_fault_streaks().unwrap()
        )
    );

    // Record source.main_red + probe on both sources; moving src_a removes src_a's stale red/probe.
    for (src, main, task, mission) in [(src_a, &old_main, t_a, m_a), (src_b, &other_main, t_b, m_b)]
    {
        store.integrator_record(&json!({"type": "source.main_red", "source": src, "main": main, "scenario": "check-tests.sh",
            "failures": [{"test": "t", "message": "f", "class": "Class::Work"}], "task": task, "mission": mission})).unwrap();
        store.integrator_record(&json!({"type": "source.main_probe", "source": src, "main": main, "scenario": "check-tests.sh",
            "task": task, "mission": mission, "probe_ms": 3_600_000, "candidate": "d".repeat(40)})).unwrap();
    }
    let moved_id = move_source(&store, src_a, &old_main, &new_main);
    assert!(
        event_ids(&store.alert_history_page(0, 100, None, "0", 0).unwrap()).contains(&moved_id)
    );
    assert_eq!(
        store.open_alert_rows_of(&["source_away"]).unwrap()[0]["key"],
        "source_away:1:1"
    );

    let reds = store.alert_source_reds().unwrap();
    let arr = reds["reds"].as_array().unwrap();
    assert_eq!((arr.len(), arr[0]["source"].as_str()), (1, Some(src_b)));
    let probes_a: i64 = client
        .query_one(
            "select count(*) from mission_source_red_probes where source = $1",
            &[&src_a],
        )
        .unwrap()
        .get(0);
    assert_eq!(probes_a, 0);

    store.migrate().unwrap();
    store.migrate().unwrap();
    assert_eq!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn alerts_and_active_alerts_bind_bigint_since_ms() {
    let (store, _schema) = store("alerts_bigint_param");
    store.alert_record(&fired("open:1", false)).unwrap();
    store.alert_record(&fired("notice:1", true)).unwrap();
    store.alert_record(&fired("cleared:1", false)).unwrap();
    store.alert_record(&cleared("cleared:1")).unwrap();

    let keys = |rows: Value| -> Vec<String> {
        let mut out: Vec<String> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["key"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    };

    // Zero window returns all active (open + notice) for active_alerts, and all rows for alerts.
    assert_eq!(
        keys(store.active_alerts(0).unwrap()),
        vec!["notice:1", "open:1"]
    );
    assert_eq!(
        keys(store.alerts(0).unwrap()),
        vec!["cleared:1", "notice:1", "open:1"]
    );

    // Explicit epoch-ms i64 (> i32::MAX) must bind as bigint in both queries (never int4).
    let epoch_since_ms: i64 = 1_797_246_000_000;
    assert!(
        keys(store.active_alerts(epoch_since_ms).unwrap())
            .iter()
            .any(|k| k == "open:1")
    );
    assert!(
        keys(store.alerts(epoch_since_ms).unwrap())
            .iter()
            .any(|k| k == "open:1")
    );

    // A future bigint cutoff keeps only open alerts in both queries.
    let future_ms = store.now_ms().unwrap().max(epoch_since_ms) + 60_000;
    assert_eq!(
        keys(store.active_alerts(future_ms).unwrap()),
        vec!["open:1"]
    );
    assert_eq!(keys(store.alerts(future_ms).unwrap()), vec!["open:1"]);
}

#[test]
fn open_alert_rows_returns_only_open_rows_with_full_cursor_and_uses_partial_index() {
    let (store, schema) = store("alerts_open_rows");
    store.alert_record(&fired("open:1", false)).unwrap();
    store.alert_record(&fired("cleared:1", false)).unwrap();
    let cleared_id = store.alert_record(&cleared("cleared:1")).unwrap();

    let full = store.alert_rows().unwrap();
    let open = store.open_alert_rows().unwrap();
    assert_eq!(open["cursor"], full["cursor"]);
    assert_eq!(open["cursor"].as_i64(), Some(cleared_id));

    let full_rows = full["rows"].as_array().unwrap();
    let open_rows = open["rows"].as_array().unwrap();
    assert_eq!(full_rows.len(), 2);
    assert_eq!(open_rows.len(), 1);
    assert_eq!(open_rows[0]["key"], "open:1");
    assert_eq!(open_rows[0]["state"], "open");

    let mut client = admin(&schema);
    client.batch_execute("analyze spawn_alerts").unwrap();
    let mut tx = client.transaction().unwrap();
    tx.batch_execute("set local enable_seqscan = off").unwrap();
    let plan: Value = tx
        .query_one(
            "explain (format json, costs off) select a.key from spawn_alerts a where a.state = 'open'",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        plan.to_string().contains("spawn_alerts_open"),
        "expected spawn_alerts_open partial index in plan: {plan}"
    );
}
