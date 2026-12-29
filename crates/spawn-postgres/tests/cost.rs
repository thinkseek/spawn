//! Consolidated cost & reconciliation contract matrix (objectives 041/048, #728, #733):
//! usage folding, pricing/suffixed resolution/backfill/seeding, daily budgets, windows/trends,
//! sessions & archive separation, 17=2+15 usage coverage + 500-row cap, model attestation &
//! relay-rewrite grading exclusion, 2x3 replay + cross-source isolation + reversible allocation,
//! CSV/JSON bill import/rollback/FX/RBAC, fixed-watermark concurrency + pg_dump/psql restore,
//! timeout duplicate-charge flagging, and SQL/core alias parity.

use std::io::Write;
use std::process::{Command, Stdio};

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::cost_reconcile::{
    AllocationBasis, AttestationKind, BillLine, SignedProviderReceipt, parse_bill_csv,
    parse_bill_json, sign_provider_receipt, verify_provider_receipt,
};
use spawn_core::event::{
    ENGINE, EndCause, EventKind, LaunchSummary, ModelProfile, NewEvent, Source,
};
use spawn_core::grading::TaskDifficulty;
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::port::EventLog;
use spawn_postgres::{
    ArchiveCounted, ArchivedMessage, Assignment, ConnectOptions, ModelPrice, PostgresStore,
    ReconciliationQuery, role_url_with_passfile,
};

mod common;
use common::{admin, schema_url, store};

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;

struct Worker {
    agent: String,
    session: String,
}

fn append(store: &PostgresStore, w: &Worker, exec: u64, src: Source, key: &str, kind: EventKind) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(&w.agent).unwrap(),
            session_id: SessionId::new(&w.session).unwrap(),
            execution_id: Some(ExecutionId::for_command(CommandId(exec))),
            source: src,
            source_event_id: Some(key.into()),
            kind,
        })
        .unwrap();
}

fn started(store: &PostgresStore, w: &Worker, exec: u64, launch_model: Option<&str>) {
    let launch = launch_model.map(|m| LaunchSummary {
        model: Some(m.into()),
        ..Default::default()
    });
    append(
        store,
        w,
        exec,
        Source::Claude,
        &format!("start-{exec}"),
        EventKind::ExecutionStarted {
            engine: ENGINE.into(),
            workspace: WorkspaceId::new("1:/workspaces/1").unwrap(),
            command_id: CommandId(exec),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch,
        },
    );
}

fn usage(
    store: &PostgresStore,
    w: &Worker,
    exec: u64,
    src: Source,
    key: &str,
    (id, model, at_ms): (&str, &str, i64),
    counts: [u64; 4],
) {
    let [
        input_tokens,
        output_tokens,
        cache_write_tokens,
        cache_read_tokens,
    ] = counts;
    append(
        store,
        w,
        exec,
        src,
        key,
        EventKind::ModelUsage {
            message_id: id.into(),
            model: model.into(),
            at_ms,
            input_tokens,
            output_tokens,
            cache_write_tokens,
            cache_read_tokens,
        },
    );
}

fn prices(input: f64) -> Value {
    json!({"model-x": {"input": input, "output": 15, "cache_write": 3.75, "cache_read": 0.3}})
}

fn near(actual: &Value, expected: f64, what: &str) {
    let got = actual.as_f64().unwrap_or(f64::NAN);
    assert!(
        (got - expected).abs() < 1e-9,
        "{what}: {actual} != {expected}"
    );
}

fn entry<'a>(v: &'a Value, list: &str, key: &str, id: &Value) -> &'a Value {
    v[list]
        .as_array()
        .and_then(|a| a.iter().find(|r| &r[key] == id))
        .unwrap_or_else(|| panic!("no {key}={id} in {list}"))
}

fn one_task(store: &PostgresStore) -> (i64, i64, Worker) {
    let m = store
        .mission_add("Work", &json!(["/tmp/src.git"]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "brief", "default")
        .unwrap();
    (
        m,
        t,
        Worker {
            agent: format!("agent_worker_w1_{t}"),
            session: format!("session_worker_w1_{t}"),
        },
    )
}

fn usd_bill(
    source: &str,
    doc: &str,
    key: &str,
    amount: &str,
    period: (i64, i64),
    at: i64,
) -> BillLine {
    BillLine {
        source: source.into(),
        document_id: doc.into(),
        line_key: key.into(),
        currency: "USD".into(),
        amount: amount.into(),
        fx_rate_to_usd: None,
        period_start_ms: period.0,
        period_end_ms: period.1,
        ingested_at_ms: at,
        model: None,
        usage_source: None,
        message_id: None,
        execution_id: None,
        account: None,
    }
}

#[test]
fn cost_folding_budgets_trends_sessions_archives_and_backfill() {
    let (store, schema) = store("cost_core_matrix");
    let (mission, _task, w) = one_task(&store);
    let now = store.database_now_ms().unwrap();
    started(&store, &w, 1, None);
    usage(
        &store,
        &w,
        1,
        Source::Claude,
        "u1",
        ("m1", "model-x", now),
        [100_000, 10_000, 0, 0],
    );
    usage(
        &store,
        &w,
        1,
        Source::Claude,
        "u2",
        ("m_unp", "vendor/unknown-20261128", now + 1),
        [1_000_000, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).unwrap(), 2);
    assert_eq!(store.cost_record(&prices(3.0)).unwrap(), 0); // idempotent idle fold

    // Window, summary, trend, and daily budget.
    store
        .mission_configure(
            mission,
            None,
            "review",
            Some(&json!({"daily_usd": 1.0})),
            None,
            &[],
        )
        .unwrap();
    let win = store
        .cost_window_for_mission(now - DAY_MS, now + 10_000, None)
        .unwrap();
    near(&win["total"]["usd"], 0.45, "0.30 in + 0.15 out");
    let sum = store.cost_summary(now - DAY_MS, now + 10_000).unwrap();
    near(&sum["total"]["usd"], 0.45, "summary total");
    let budgets = store.cost_budgets(now - 1000, now + 1000).unwrap();
    near(&budgets[0]["budget_usd"], 1.0, "budget");
    near(&budgets[0]["spent_usd"], 0.45, "spent");
    assert_eq!(
        store
            .cost_trend_for_mission(now - 2 * HOUR_MS, now + HOUR_MS, HOUR_MS, None)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        store
            .cost_trend_for_mission(now, now, HOUR_MS, None)
            .unwrap(),
        json!([])
    );

    // Sessions & archives count separately from engines, and backfill is owner-only.
    assert_sessions_archives_and_backfill(&store, &schema, &w, now);
}

fn assert_sessions_archives_and_backfill(
    store: &PostgresStore,
    schema: &str,
    w: &Worker,
    now: i64,
) {
    let amsg = [
        ArchivedMessage {
            agent_id: w.agent.clone(),
            message_id: "arch1".into(),
            model: "model-x".into(),
            at_ms: now - DAY_MS,
            input: 1_000_000,
            output: 0,
            cache_write: 0,
            cache_read: 0,
        },
        ArchivedMessage {
            agent_id: "agent_nobody_9".into(),
            message_id: "stray".into(),
            model: "model-x".into(),
            at_ms: now,
            input: 5,
            output: 0,
            cache_write: 0,
            cache_read: 0,
        },
    ];
    assert_eq!(
        store.cost_archive_record(&prices(3.0), &amsg).unwrap(),
        ArchiveCounted {
            counted: 1,
            unplaced: 1
        }
    );

    assert_backfill_and_price_registration(store, schema, w, now);
}

fn assert_backfill_and_price_registration(
    store: &PostgresStore,
    schema: &str,
    w: &Worker,
    now: i64,
) {
    let back_p =
        json!({"vendor/unknown": {"input": 2.0, "output": 0, "cache_write": 0, "cache_read": 0}});
    assert_eq!(store.cost_backfill_unpriced(&back_p).unwrap(), 1);
    assert_eq!(store.cost_backfill_unpriced(&back_p).unwrap(), 0);
    store.cost_seed(&prices(3.0), &prices(4.0)).unwrap();
    assert_eq!(
        store
            .cost_price(
                &json!({}),
                "new-m",
                &ModelPrice::Like("model-x".into()),
                None
            )
            .unwrap()
            .1,
        0
    );
    usage(
        store,
        w,
        1,
        Source::Claude,
        "u3",
        ("m_new", "new-m", now + 2),
        [1_000_000, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&json!({})).unwrap(), 1);
    assert!(
        store
            .cost_window_for_mission(now - DAY_MS, now + 10_000, None)
            .unwrap()["total"]["usd"]
            .as_f64()
            .unwrap()
            > 4.0
    );

    let rurl = role_url_with_passfile(&schema_url(schema), "spawn_reader", None).unwrap();
    let reader = PostgresStore::connect_with_options(&rurl, &ConnectOptions::default()).unwrap();
    assert!(reader.cost_backfill_unpriced(&back_p).is_err());
}

fn seed_coverage_sample_17(db: &mut Client, now: i64, fin: i64) {
    db.execute("insert into spawn_node_state (name,node_id,pubkey,status,beat) values ('n252',repeat('a',64),decode(repeat('ab',32),'hex'),'active','{\"node_version\":\"0.1.25\"}'::jsonb)", &[]).unwrap();
    let add_job = |db: &mut Client,
                   job: &str,
                   state: &str,
                   exit: Option<i32>,
                   att: i32,
                   req: &str| {
        let spec = if req.is_empty() {
            json!({"inputs":{"engine":"claude"}})
        } else {
            json!({"inputs":{"engine":"claude","model":req}})
        };
        db.execute("insert into spawn_remote_jobs (job_id,kind,state,mission_id,task_id,spec,enqueued_at_ms,finished_at_ms,exit_code,attempts,node_id) values ($1,'agent',$2,1,42,$3,$4,$5,$6,$7,repeat('a',64))",
            &[&job, &state, &spec, &(fin - HOUR_MS), &fin, &exit, &att]).unwrap();
    };
    let add_obs = |db: &mut Client, exec: &str, fid: &str, k: &str| {
        db.query("select * from spawn_append_trusted('agent_cov','session_cov',$1,'observer',$2,$3)",
            &[&exec, &k, &json!({"name":"agent.observed","detail":{"terminal_address":"n/t","engine":"claude","fidelity":fid,"event_kind":"assistant_message"}})]).unwrap();
    };
    let add_use = |db: &mut Client, exec: &str, msg: &str, model: &str, at: i64, k: &str| {
        db.query("select * from spawn_append_trusted('agent_cov','session_cov',$1,'usage',$2,$3)",
            &[&exec, &k, &json!({"name":"model.usage","detail":{"message_id":msg,"model":model,"at_ms":at,"input_tokens":1_000_000,"output_tokens":0,"cache_write_tokens":0,"cache_read_tokens":0}})]).unwrap();
    };
    for (j, m, mdl) in [
        ("agent-728-priced", "m-p", "claude-sonnet-4-5"),
        ("agent-728-unp", "m-u", "vendor/unknown-x"),
    ] {
        add_job(db, j, "completed", Some(0), 1, "claude-opus-5-5");
        add_use(db, &format!("exec_{j}"), m, mdl, now - 120_000, m);
    }
    for i in 0..5 {
        let j = format!("agent-728-scr-{i:02}");
        add_job(db, &j, "completed", Some(0), 1, "");
        add_obs(db, &format!("exec_{j}"), "screen_only", &format!("s{i}"));
    }
    for i in 0..4 {
        let j = format!("agent-728-unk-{i:02}");
        add_job(db, &j, "completed", Some(0), if i == 0 { 2 } else { 1 }, "");
        add_obs(
            db,
            &format!("exec_{j}"),
            "session_enriched",
            &format!("k{i}"),
        );
    }
    for i in 0..3 {
        add_job(
            db,
            &format!("agent-728-noex-{i:02}"),
            "completed",
            Some(0),
            1,
            "",
        );
    }
    for (i, st) in ["dead_letter", "cancelled", "fallback_local"]
        .iter()
        .enumerate()
    {
        let j = format!("agent-728-fail-{i:02}");
        add_job(
            db,
            &j,
            st,
            if *st == "dead_letter" { Some(1) } else { None },
            1,
            "",
        );
        add_obs(
            db,
            &format!("exec_{j}"),
            "session_enriched",
            &format!("f{i}"),
        );
    }
}

#[test]
fn coverage_17_sample_late_usage_and_500_row_cap() {
    let (store, schema) = store("cost_coverage_matrix");
    let mut db = admin(&schema);
    let now = store.database_now_ms().unwrap();
    seed_coverage_sample_17(&mut db, now, now - 60_000);

    let p = json!({"claude-sonnet-4-5": {"input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.3}});
    assert_eq!(store.cost_record(&p).unwrap(), 2);
    let c1 = store
        .cost_coverage_for_mission(now - HOUR_MS, now, None)
        .unwrap();
    assert_eq!(
        (
            &c1["total"],
            &c1["with_usage"],
            &c1["missing"],
            &c1["collected"],
            &c1["collected_unpriced"],
            &c1["model_mismatch"]
        ),
        (
            &json!(17),
            &json!(2),
            &json!(15),
            &json!(1),
            &json!(1),
            &json!(2)
        )
    );
    assert_eq!(
        c1["reasons"],
        json!({"unsupported": 5, "unknown": 4, "no_execution": 3, "failed": 3})
    );

    db.query("select * from spawn_append_trusted('agent_cov','session_cov','exec_agent-728-noex-00','usage','late',$1)",
        &[&json!({"name":"model.usage","detail":{"message_id":"m-late","model":"claude-sonnet-4-5","at_ms":now - 10 * HOUR_MS,"input_tokens":1_000_000,"output_tokens":0,"cache_write_tokens":0,"cache_read_tokens":0}})]).unwrap();
    assert_eq!(store.cost_record(&p).unwrap(), 1);
    let c2 = store
        .cost_coverage_for_mission(now - HOUR_MS, now, None)
        .unwrap();
    assert_eq!(
        (
            &c2["with_usage"],
            &c2["missing"],
            &c2["reasons"]["no_execution"]
        ),
        (&json!(3), &json!(14), &json!(2))
    );

    db.batch_execute(&format!("insert into spawn_remote_jobs (job_id,kind,state,spec,enqueued_at_ms,finished_at_ms,exit_code,node_id) select 'agent-728-cap-'||lpad(i::text,4,'0'),'agent','completed','{{\"inputs\":{{\"engine\":\"claude\"}}}}'::jsonb,{now}-3601000,{now}-1000,0,repeat('a',64) from generate_series(1,505) s(i)")).unwrap();
    let cap = store
        .cost_coverage_for_mission(now - HOUR_MS, now, None)
        .unwrap();
    assert_eq!(
        (&cap["total"], &cap["listed"], &cap["truncated"]),
        (&json!(522), &json!(500), &json!(true))
    );
}

#[test]
fn reconcile_attestation_relay_exclusion_replay_isolation_and_alias_parity() {
    let (store, schema) = store("cost_reconcile_attest");
    let mut db = admin(&schema);
    let now = store.database_now_ms().unwrap();
    for rec in [
        json!({"type": "preset.registered", "preset_id": "p-733", "engine_label": "claude", "model_label": "claude-opus-5-5", "model_profile": "default", "cost_rank": 1}),
        json!({"type": "preset.onboarded", "preset_id": "p-733", "from_state": "unexamined", "to_state": "active", "to_grade": "l2", "passed": 3, "total": 3, "failed_cases": [], "suite": "evals/733"}),
    ] {
        store.grading_record(&rec).unwrap();
    }
    let m = store
        .mission_add("Attest", &json!(["/tmp/src.git"]), "human")
        .unwrap();
    let mk_p = |name: &str, brief: &str| {
        let t = store
            .task_assign_as(&Assignment {
                difficulty: 2,
                preset: Some("p-733"),
                ..Assignment::new(m, "ephemeral", name, brief, "default")
            })
            .unwrap();
        (
            t,
            Worker {
                agent: format!("agent_worker_{name}_{t}"),
                session: format!("session_worker_{name}_{t}"),
            },
        )
    };
    let (t_ok, w_ok) = mk_p("ok", "Clean");
    let (t_rel, w_rel) = mk_p("rel", "Relay");
    started(&store, &w_ok, 1, Some("claude-opus-5-5"));
    started(&store, &w_rel, 2, Some("claude-opus-5-5"));
    usage(
        &store,
        &w_ok,
        1,
        Source::Claude,
        "ok",
        ("m-ok", "claude-opus-5-5", now),
        [1_000_000, 0, 0, 0],
    );
    usage(
        &store,
        &w_rel,
        2,
        Source::Claude,
        "rel",
        ("m-rel", "relay-proxy-rewritten", now + 1),
        [1_000_000, 0, 0, 0],
    );
    // 2x3 replay + cross-source isolation on w_ok.
    append(
        &store,
        &w_ok,
        1,
        Source::Bridge,
        "end-1",
        EventKind::ExecutionEnded {
            exit_code: Some(0),
            cause: EndCause::Exited,
            signal: None,
            evidence: None,
        },
    );
    started(&store, &w_ok, 3, Some("claude-opus-5-5"));
    usage(
        &store,
        &w_ok,
        3,
        Source::Claude,
        "rep-1",
        ("m-ok", "claude-opus-5-5", now),
        [500_000, 0, 0, 0],
    );
    usage(
        &store,
        &w_ok,
        4,
        Source::Usage,
        "iso-1",
        ("m-ok", "claude-opus-5-5", now + 2),
        [500_000, 0, 0, 0],
    );
    let p = json!({"claude-opus-5-5": {"input": 5, "output": 25, "cache_write": 6.25, "cache_read": 0.5}});
    assert_eq!(store.cost_record(&p).unwrap(), 3);

    // Signed receipt verification, attestation, grading exclusion, and alias parity.
    assert_attestation_and_alias_parity(&store, &mut db, now, t_ok, t_rel);
}

fn assert_attestation_and_alias_parity(
    store: &PostgresStore,
    db: &mut Client,
    now: i64,
    t_ok: i64,
    t_rel: i64,
) {
    let key = b"trusted-provider-key";
    let mut rcpt = SignedProviderReceipt {
        usage_source: "claude".into(),
        message_id: "m-ok".into(),
        attested_model: "claude-opus-5-5".into(),
        provider_receipt_id: "r1".into(),
        issued_at_ms: now,
        kind: AttestationKind::Signature {},
        signature_hex: "00".repeat(32),
    };
    assert!(verify_provider_receipt(&rcpt, key).is_err());
    rcpt.signature_hex = sign_provider_receipt(&rcpt, key);
    assert!(
        store
            .cost_attest_verified(&verify_provider_receipt(&rcpt, key).unwrap())
            .unwrap()
    );

    let rec = store
        .cost_reconciliation(now - DAY_MS, now + 10_000, &ReconciliationQuery::default())
        .unwrap();
    assert_eq!(
        (
            &entry(&rec, "executions", "task_id", &json!(t_ok))["attested_model"],
            &entry(&rec, "executions", "task_id", &json!(t_rel))["grading_excluded"]
        ),
        (&json!("claude-opus-5-5"), &json!(true))
    );
    for (t, cmd) in [(t_ok, 10), (t_rel, 11)] {
        store.task_delivered(t, cmd).unwrap();
        assert!(store.task_reported(t, "done").unwrap());
        store.task_review(t, true, "ok", None).unwrap();
    }
    let outcomes = store
        .grading_outcomes("p-733", TaskDifficulty::L2, 0)
        .unwrap();
    assert_eq!((outcomes.len(), outcomes[0].task_id), (1, t_ok));

    for (req, rep, att, want) in [
        (
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-neon-high"),
            None,
            false,
        ),
        (
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-neon-xhigh"),
            Some("gemini-4-neon"),
            false,
        ),
        (
            Some("claude-opus-5-5"),
            Some("claude-opus-5-5-20261128-high"),
            None,
            false,
        ),
        (
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-neon-high"),
            Some("gemini-4-hydrogen"),
            true,
        ),
        (
            Some("gemini-4-neon"),
            Some("gemini-4-hydrogen-high"),
            None,
            true,
        ),
        (
            Some("claude-opus-5-5"),
            Some("claude-sonnet-4-5"),
            None,
            true,
        ),
        (Some("-high-20261128"), Some("gemini-4-neon"), None, false),
    ] {
        let got: bool = db
            .query_one(
                "select spawn_cost_model_mismatch($1,$2,$3)",
                &[&req, &rep, &att],
            )
            .unwrap()
            .get(0);
        assert_eq!(got, want, "({req:?},{rep:?},{att:?})");
    }
    assert_fireworks_alias_and_price_parity(db);
}

fn assert_fireworks_alias_and_price_parity(db: &mut Client) {
    for (req, rep, want) in [
        (
            "passthrough/accounts/fireworks/models/deepseek-v4p1-flash-1214",
            "deepseek-v4p1-flash-1214",
            false,
        ),
        (
            "passthrough/accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
            "deepseek-v4p1-flash-1214",
            false,
        ),
        (
            "passthrough/accounts/fireworks/models/deepseek-v4p1-flash-1214",
            "claude-opus-5-5",
            true,
        ),
    ] {
        let got: bool = db
            .query_one(
                "select spawn_cost_model_mismatch($1,$2,$3)",
                &[&Some(req), &Some(rep), &None::<&str>],
            )
            .unwrap()
            .get(0);
        assert_eq!(got, want, "({req},{rep})");
    }
    let fw_prices = json!({
        "deepseek-v4p1-flash-1214": {"input": 0.27, "output": 1.1, "cache_write": 0.27, "cache_read": 0.07},
        "glm-5p3-flash": {"input": 0.2, "output": 0.6, "cache_write": 0.2, "cache_read": 0.02},
    });
    for fw_model in [
        "passthrough/accounts/fireworks/models/deepseek-v4p1-flash-1214",
        "passthrough/accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
        "accounts/fireworks/routers/glm-5p3-flash-ultrafast",
    ] {
        let got: Option<Value> = db
            .query_one(
                "select spawn_cost_price_lookup($1::jsonb, $2)",
                &[&fw_prices, &fw_model],
            )
            .unwrap()
            .get(0);
        assert!(got.is_some(), "SQL lookup should price {fw_model}");
    }
}

#[test]
fn reconcile_bills_fx_watermark_backup_restore_and_duplicate_charge_chain() {
    let (store, schema) = store("cost_reconcile_bills");
    let (mission, _task, w) = one_task(&store);
    let now = store.database_now_ms().unwrap();
    started(&store, &w, 1, None);
    usage(
        &store,
        &w,
        1,
        Source::Claude,
        "b1",
        ("m-b1", "model-x", now),
        [1_000_000, 0, 0, 0],
    );
    store.cost_record(&prices(10.0)).unwrap();

    let q = ReconciliationQuery::default();
    assert_eq!(
        store
            .cost_reconciliation(now - DAY_MS, now + 10_000, &q)
            .unwrap()["summary"]["status"],
        json!("unreconciled_no_bill")
    );

    // CSV (EUR, missing FX) -> FX set -> JSON (USD) -> reconciled + reversible allocation + reader RBAC.
    let csv = format!(
        "source,document_id,line_key,currency,amount,period_start_ms,period_end_ms,ingested_at_ms,model,message_id\nprovider-csv,inv-eur,l1,EUR,10.00,{},{},{},model-x,m-b1\n",
        now - 1000,
        now + 5000,
        now + 10
    );
    let csv_lines = parse_bill_csv(&csv, now + 10).unwrap();
    assert_eq!(store.cost_bill_import(&csv_lines).unwrap().inserted, 1);
    assert_eq!(
        store
            .cost_bill_import(&csv_lines)
            .unwrap()
            .skipped_duplicate,
        1
    );
    assert_eq!(
        store
            .cost_reconciliation(now - DAY_MS, now + 10_000, &q)
            .unwrap()["summary"]["status"],
        json!("unreconciled_missing_fx")
    );

    store
        .cost_fx_set("EUR", now, "1.15", "ecb", Some(now + 20))
        .unwrap();
    let api_lines = parse_bill_json(&format!(r#"{{"source":"provider-api","document_id":"inv-usd","currency":"USD","period_start_ms":{},"period_end_ms":{},"ingested_at_ms":{},"lines":[{{"line_key":"l1","amount":"0.50"}}]}}"#, now - 1000, now + 5000, now + 25), now + 25).unwrap();
    assert_eq!(store.cost_bill_import(&api_lines).unwrap().inserted, 1);

    let rurl = role_url_with_passfile(&schema_url(&schema), "spawn_reader", None).unwrap();
    let reader = PostgresStore::connect_with_options(&rurl, &ConnectOptions::default()).unwrap();
    let rec = reader
        .cost_reconciliation(now - DAY_MS, now + 10_000, &q)
        .unwrap();
    assert_eq!(rec["summary"]["status"], json!("reconciled"));
    near(&rec["summary"]["actual_usd"], 12.0, "10*1.15 + 0.50");
    assert!(
        reader.cost_bill_import(&api_lines).is_err()
            && reader.cost_fx_set("EUR", now, "1.2", "ecb", None).is_err()
    );
    let no_alloc = store
        .cost_reconciliation(
            now - DAY_MS,
            now + 10_000,
            &ReconciliationQuery {
                allocation: AllocationBasis::None {},
                ..q
            },
        )
        .unwrap();
    assert_eq!(
        entry(&no_alloc, "executions", "execution", &json!("exec_1"))["allocated_actual_usd"],
        Value::Null
    );

    assert_watermark_restore_and_dup_chain(&store, &schema, mission, &w, now, q);
}

fn assert_watermark_restore_and_dup_chain(
    store: &PostgresStore,
    schema: &str,
    mission: i64,
    w: &Worker,
    now: i64,
    q: ReconciliationQuery,
) {
    let mut db = admin(schema);
    let row = db
        .query_one(
            "select coalesce((select max(id) from spawn_events), 0)::bigint, \
                    greatest( \
                      coalesce((select max(recorded_at_ms) from spawn_cost_messages), 0), \
                      coalesce((select max(ingested_at_ms) from spawn_cost_bills), 0), \
                      coalesce((select max(ingested_at_ms) from spawn_cost_fx_rates), 0), \
                      (extract(epoch from clock_timestamp()) * 1000)::bigint \
                    )::bigint",
            &[],
        )
        .unwrap();
    let wm = spawn_postgres::CostWatermark {
        event_id: row.get(0),
        as_of_ms: row.get(1),
    };
    let wmq = ReconciliationQuery {
        watermark_event_id: Some(wm.event_id),
        watermark_ms: Some(wm.as_of_ms),
        ..q
    };
    let base = store
        .cost_reconciliation(now - DAY_MS, now + 60_000, &wmq)
        .unwrap();
    usage(
        store,
        w,
        1,
        Source::Claude,
        "after-wm",
        ("m-after", "model-x", now + 50),
        [1_000_000, 0, 0, 0],
    );
    store.cost_record(&prices(10.0)).unwrap();
    store
        .cost_bill_import(&[usd_bill(
            "api",
            "after-doc",
            "l1",
            "5.00",
            (now - 1000, now + 60_000),
            wm.as_of_ms + 500,
        )])
        .unwrap();
    assert_eq!(
        store
            .cost_reconciliation(now - DAY_MS, now + 60_000, &wmq)
            .unwrap(),
        base
    );

    let pg_dump = Command::new("pg_dump")
        .args([
            "--no-owner",
            "--no-privileges",
            "--schema",
            schema,
            &common::url(),
        ])
        .output()
        .unwrap();
    assert!(pg_dump.status.success());
    let restored = common::Schema::new("cost_733_restored");
    let sql = String::from_utf8_lossy(&pg_dump.stdout).replace(schema, &restored);
    let mut psql = Command::new("psql")
        .args(["-X", "-v", "ON_ERROR_STOP=1", &common::url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    psql.stdin
        .as_mut()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    assert!(psql.wait_with_output().unwrap().status.success());
    let rstore =
        PostgresStore::connect_with_options(&schema_url(&restored), &ConnectOptions::default())
            .unwrap();
    rstore.migrate().unwrap();
    assert_eq!(
        rstore
            .cost_reconciliation(now - DAY_MS, now + 60_000, &wmq)
            .unwrap(),
        base
    );

    assert_dup_charge_chain(store, schema, mission, now);
}

fn assert_dup_charge_chain(store: &PostgresStore, schema: &str, mission: i64, now: i64) {
    assert_eq!(
        store
            .cost_bill_rollback("provider-api", "inv-usd")
            .unwrap()
            .deleted,
        1
    );
    let mut db = admin(schema);
    let dup_task = store
        .task_assign(mission, "ephemeral", "w2", "dup", "default")
        .unwrap();
    db.execute("insert into spawn_remote_jobs (job_id,kind,state,mission_id,task_id,spec,cost,enqueued_at_ms,finished_at_ms,exit_code,attempts,result) values ('job-733-t1','agent','dead_letter',$1,$2,'{\"inputs\":{\"model\":\"claude-opus-5-5\"}}'::jsonb,'{\"charge_uncertain\":true}'::jsonb,$3,$4,124,1,'{\"reason\":\"request_timeout\"}'::jsonb)", &[&mission, &dup_task, &(now - 120_000), &(now - 60_000)]).unwrap();
    db.execute("insert into spawn_remote_jobs (job_id,kind,state,mission_id,task_id,spec,enqueued_at_ms,finished_at_ms,exit_code,attempts) values ('job-733-t2','agent','completed',$1,$2,'{\"inputs\":{\"model\":\"claude-opus-5-5\"}}'::jsonb,$3,$4,0,2)", &[&mission, &dup_task, &(now - 50_000), &(now - 10_000)]).unwrap();
    let mut b1 = usd_bill(
        "api",
        "inv-dup",
        "a1",
        "5.00",
        (now - 180_000, now + 10_000),
        now,
    );
    b1.execution_id = Some("exec_job-733-t1".into());
    let mut b2 = usd_bill(
        "api",
        "inv-dup",
        "a2",
        "5.00",
        (now - 180_000, now + 10_000),
        now,
    );
    b2.execution_id = Some("exec_job-733-t2".into());
    store.cost_bill_import(&[b1, b2]).unwrap();
    let dup_rec = store
        .cost_reconciliation(
            now - DAY_MS,
            now + 10_000,
            &ReconciliationQuery {
                task_id: Some(dup_task),
                ..ReconciliationQuery::default()
            },
        )
        .unwrap();
    assert_eq!(
        (
            &dup_rec["summary"]["auto_reversed"],
            &dup_rec["summary"]["potential_duplicate_charges"]
        ),
        (&json!(false), &json!(2))
    );
    assert_eq!(
        entry(
            &dup_rec,
            "executions",
            "execution",
            &json!("exec_job-733-t1")
        )["duplicate_charge_reason"],
        json!("timeout_possible_charge_retry")
    );
}

#[test]
fn cost_archive_lookup_uses_agent_exec_started_index_and_drops_dead_indexes() {
    let (store, schema) = store("cost_archive_exec_idx");
    let mut client = admin(&schema);

    // Simulate legacy live DB having all 4 0-scan indexes, then verify migrate() drops them.
    client
        .batch_execute(
            "create index if not exists spawn_dispatch_audit_time on spawn_dispatch_audit (at_ms desc); \
             create index if not exists spawn_dispatch_audit_task on spawn_dispatch_audit (task_id, id desc) where task_id is not null; \
             create index if not exists spawn_remote_jobs_judging on spawn_remote_jobs (judging_id) where judging_id is not null; \
             create index if not exists coord_splits_mission on coord_splits (mission);",
        )
        .unwrap();
    store.migrate().unwrap();

    for dead in [
        "spawn_dispatch_audit_time",
        "spawn_dispatch_audit_task",
        "spawn_remote_jobs_judging",
        "coord_splits_mission",
    ] {
        let count: i64 = client
            .query_one(
                "select count(*) from pg_indexes where schemaname = current_schema() and indexname = $1",
                &[&dead],
            )
            .unwrap()
            .get(0);
        assert_eq!(count, 0, "0-scan index {dead} must be dropped by migrate()");
    }

    let present: i64 = client
        .query_one(
            "select count(*) from pg_indexes where schemaname = current_schema() and indexname = 'spawn_events_agent_exec_started'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        present, 1,
        "missing partial index spawn_events_agent_exec_started"
    );

    // Seed execution.started events across multiple agents and verify EXPLAIN uses the partial index.
    for i in 1..=25_u64 {
        let w = Worker {
            agent: format!("agent_arch_{i}"),
            session: format!("session_arch_{i}"),
        };
        started(&store, &w, i, Some("claude-sonnet-4-5"));
    }
    client.batch_execute("analyze spawn_events").unwrap();

    let mut tx = client.transaction().unwrap();
    tx.batch_execute(
        "set local enable_seqscan = off; set local plan_cache_mode = force_generic_plan",
    )
    .unwrap();
    let now = store.now_ms().unwrap();
    let latest_plan: Value = tx
        .query_one(
            "explain (format json, costs off) \
             select s.execution_id, s.session_id, s.recorded_at_ms \
               from spawn_events s \
              where s.agent_id = $1 and s.event_name = 'execution.started' \
                and s.execution_id is not null and s.recorded_at_ms <= $2 \
              order by s.recorded_at_ms desc, s.id desc limit 1",
            &[&"agent_arch_1", &now],
        )
        .unwrap()
        .get(0);
    assert!(
        latest_plan
            .to_string()
            .contains("spawn_events_agent_exec_started"),
        "expected spawn_events_agent_exec_started in latest plan: {latest_plan}"
    );
    let earliest_plan: Value = tx
        .query_one(
            "explain (format json, costs off) \
             select s.execution_id, s.session_id, s.recorded_at_ms \
               from spawn_events s \
              where s.agent_id = $1 and s.event_name = 'execution.started' \
                and s.execution_id is not null \
              order by s.recorded_at_ms, s.id limit 1",
            &[&"agent_arch_1"],
        )
        .unwrap()
        .get(0);
    assert!(
        earliest_plan
            .to_string()
            .contains("spawn_events_agent_exec_started"),
        "expected spawn_events_agent_exec_started in earliest plan: {earliest_plan}"
    );
}

fn model_prices_grade_failure_trigger(schema: &str, condition: &str, sqlstate: &str) {
    let mut client = admin(schema);
    client
        .batch_execute(&format!(
            "create sequence {schema}.cost_price_grading_seq;
             create function {schema}.cost_price_grading_fail() returns trigger
             language plpgsql as $$
             begin
                 if nextval('{schema}.cost_price_grading_seq') {condition} then
                     raise exception 'simulated grading rejection' using errcode = '{sqlstate}';
                 end if;
                 return new;
             end $$;
             create trigger cost_price_grading_fail before insert on {schema}.grading_presets
                 for each row execute function {schema}.cost_price_grading_fail();"
        ))
        .unwrap();
}

fn model_price_row(client: &mut Client, model: &str) -> Option<(Value, String, i64)> {
    client
        .query_opt(
            "select rates, source, updated_at_ms from spawn_model_prices where model = $1",
            &[&model],
        )
        .unwrap()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
}

fn model_price_registered(preset_id: &str, model: &str) -> Value {
    json!({
        "type": "preset.registered", "preset_id": preset_id, "engine_label": "claude",
        "model_label": model, "model_profile": "default", "cost_rank": 1,
    })
}

#[test]
fn failed_grading_restores_prior_price_and_removes_new_price() {
    let (store, schema) = store("model_prices_atomicity");
    let mut client = admin(&schema);
    let old_rates = json!({"input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.3});
    client
        .execute(
            "insert into spawn_model_prices (model, rates, source, updated_at_ms)
             values ('model-x', $1, 'builtin', 111)",
            &[&old_rates],
        )
        .unwrap();
    model_prices_grade_failure_trigger(&schema, "% 2 = 0", "22023");

    let record = model_price_registered("atomic-existing", "model-x");
    let err = store
        .cost_price(
            &json!({}),
            "model-x",
            &ModelPrice::Rates([9.0, 18.0, 4.0, 1.0]),
            Some(&record),
        )
        .expect_err("grading rejection must fail");
    assert!(
        err.to_string().contains("simulated grading rejection"),
        "{err}"
    );
    assert_eq!(
        model_price_row(&mut client, "model-x"),
        Some((old_rates, "builtin".to_string(), 111)),
        "the prior price row must be restored"
    );
    let events: i64 = client
        .query_one(
            "select count(*) from spawn_events where event_name = 'grading.recorded'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(events, 0, "rolled-back grading must leave no event");

    let fresh = model_price_registered("atomic-new", "new-model");
    store
        .cost_price(
            &json!({}),
            "new-model",
            &ModelPrice::Rates([7.0, 14.0, 3.0, 0.5]),
            Some(&fresh),
        )
        .expect_err("grading rejection must fail for a new model too");
    assert_eq!(
        model_price_row(&mut client, "new-model"),
        None,
        "a new price row must be removed on grading failure"
    );
}

#[test]
fn serialization_failure_recording_grading_retries_cleanly() {
    let (store, schema) = store("model_prices_retry");
    let mut client = admin(&schema);
    model_prices_grade_failure_trigger(&schema, "= 2", "40001");
    let record = model_price_registered("retry-preset", "retry-model");
    let rates = json!({"input": 4.0, "output": 16.0, "cache_write": 4.0, "cache_read": 0.4});
    let prices = json!({"retry-model": rates.clone()});
    let (event, count) = store
        .cost_price(
            &prices,
            "retry-model",
            &ModelPrice::Rates([4.0, 16.0, 4.0, 0.4]),
            Some(&record),
        )
        .expect("serialization failure must be retried");
    assert!(event.unwrap() > 0);
    assert_eq!(count, 0);
    let stored = model_price_row(&mut client, "retry-model").unwrap();
    assert_eq!((stored.0, stored.1.as_str()), (rates, "registered"));
    assert!(stored.2 > 0);
    let presets: i64 = client
        .query_one(
            "select count(*) from grading_presets where preset_id = 'retry-preset'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(presets, 1);
}
