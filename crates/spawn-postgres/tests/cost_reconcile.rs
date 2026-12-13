//! Model attestation, cross-source isolation, sanitized bill reconciliation,
//! fixed-watermark stability, backup/restore reconciliation, and timeout
//! duplicate-charge attempt-chain flagging (GitHub #733).
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use serde_json::{Value, json};
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::port::EventLog;
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, store};

const DAY_MS: i64 = 86_400_000;

struct Worker {
    agent: String,
    session: String,
}

fn append(store: &PostgresStore, worker: &Worker, execution: u64, key: &str, kind: EventKind) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(&worker.agent).expect("valid agent"),
            session_id: SessionId::new(&worker.session).expect("valid session"),
            execution_id: Some(ExecutionId::for_command(CommandId(execution))),
            source: Source::Claude,
            source_event_id: Some(key.to_string()),
            kind,
        })
        .expect("append");
}

fn started(store: &PostgresStore, worker: &Worker, execution: u64) {
    append(
        store,
        worker,
        execution,
        &format!("start-{execution}"),
        EventKind::ExecutionStarted {
            engine: ENGINE.to_string(),
            workspace: WorkspaceId::new("1:/workspaces/1").expect("valid"),
            command_id: CommandId(execution),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: None,
        },
    );
}

fn usage(
    store: &PostgresStore,
    worker: &Worker,
    execution: u64,
    (id, model, at_ms): (&str, &str, i64),
    counts: [u64; 4],
) {
    let [input, output, cache_write, cache_read] = counts;
    append(
        store,
        worker,
        execution,
        &format!("usage:{id}:{input}:{output}:{cache_write}:{cache_read}"),
        EventKind::ModelUsage {
            message_id: id.to_string(),
            model: model.to_string(),
            at_ms,
            input_tokens: input,
            output_tokens: output,
            cache_write_tokens: cache_write,
            cache_read_tokens: cache_read,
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
        "{what}: {actual}, expected {expected}"
    );
}

fn entry<'a>(answer: &'a Value, list: &str, key: &str, id: &Value) -> &'a Value {
    answer[list]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| &row[key] == id))
        .unwrap_or_else(|| panic!("no {key} {id} in {list}: {answer}"))
}

fn one_task(store: &PostgresStore) -> (i64, i64, Worker) {
    let mission = store
        .mission_add("Work", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    let task = store
        .task_assign(mission, "ephemeral", "w1", "brief", "default")
        .expect("assign");
    let worker = Worker {
        agent: format!("agent_worker_w1_{task}"),
        session: format!("session_worker_w1_{task}"),
    };
    (mission, task, worker)
}

fn reviewed(store: &PostgresStore, task: i64, command: i64, accept: bool) {
    store.task_delivered(task, command).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    store
        .task_review(task, accept, "note", None)
        .expect("review");
}

fn usd_bill(
    source: &str,
    doc: &str,
    line_key: &str,
    amount: &str,
    period: (i64, i64),
    ingested_at_ms: i64,
) -> spawn_core::cost_reconcile::BillLine {
    spawn_core::cost_reconcile::BillLine {
        source: source.into(),
        document_id: doc.into(),
        line_key: line_key.into(),
        currency: "USD".into(),
        amount: amount.into(),
        fx_rate_to_usd: None,
        period_start_ms: period.0,
        period_end_ms: period.1,
        ingested_at_ms,
        model: None,
        usage_source: None,
        message_id: None,
        execution_id: None,
        account: None,
    }
}

fn started_with_model(store: &PostgresStore, worker: &Worker, execution: u64, model: &str) {
    append(
        store,
        worker,
        execution,
        &format!("start-{execution}"),
        EventKind::ExecutionStarted {
            engine: ENGINE.to_string(),
            workspace: WorkspaceId::new("1:/workspaces/1").expect("ws"),
            command_id: CommandId(execution),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: Some(spawn_core::event::LaunchSummary {
                model: Some(model.to_string()),
                ..Default::default()
            }),
        },
    );
}

fn restore_schema_from_dump(schema: &str) -> (PostgresStore, common::Schema) {
    use std::process::{Command, Stdio};
    let dump = Command::new("pg_dump")
        .args([
            "--no-owner",
            "--no-privileges",
            "--schema",
            schema,
            &common::url(),
        ])
        .output()
        .expect("pg_dump");
    assert!(
        dump.status.success(),
        "pg_dump: {}",
        String::from_utf8_lossy(&dump.stderr)
    );
    let restored = common::Schema::new("cost_733_restored");
    let sql = String::from_utf8_lossy(&dump.stdout).replace(schema, &restored);
    let mut psql = Command::new("psql")
        .args(["-X", "-v", "ON_ERROR_STOP=1", &common::url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("psql");
    std::io::Write::write_all(psql.stdin.as_mut().expect("stdin"), sql.as_bytes())
        .expect("write dump");
    let out = psql.wait_with_output().expect("wait psql");
    assert!(
        out.status.success(),
        "restore: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let store = PostgresStore::connect_with_options(
        &common::schema_url(&restored),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("restored connect");
    store.migrate().expect("restored migrate");
    (store, restored)
}

fn setup_preset_733(store: &PostgresStore) -> i64 {
    for rec in [
        json!({"type": "preset.registered", "preset_id": "p-733", "engine_label": "claude",
               "model_label": "claude-opus-5-5", "model_profile": "default", "cost_rank": 1}),
        json!({"type": "preset.onboarded", "preset_id": "p-733", "from_state": "unexamined",
               "to_state": "active", "to_grade": "l2", "passed": 3, "total": 3,
               "failed_cases": [], "suite": "evals/733"}),
    ] {
        store.grading_record(&rec).expect("grading setup");
    }
    store
        .mission_add("Attest", &json!(["/tmp/source.git"]), "human")
        .expect("m")
}

fn assign_preset_733(
    store: &PostgresStore,
    mission: i64,
    name: &str,
    brief: &str,
) -> (i64, Worker) {
    let task = store
        .task_assign_as(&spawn_postgres::Assignment {
            difficulty: 2,
            preset: Some("p-733"),
            ..spawn_postgres::Assignment::new(mission, "ephemeral", name, brief, "default")
        })
        .expect("assign");
    let worker = Worker {
        agent: format!("agent_worker_{name}_{task}"),
        session: format!("session_worker_{name}_{task}"),
    };
    (task, worker)
}

/// Issue #733 (1): separate `requested_model`, `reported_model`, and
/// `attested_model` (strictly verifiable receipt/signature/bill only; NULL
/// when absent). A simulated relay rewrite surfaces the mismatch without
/// inferring a vendor and excludes the conflicting sample from grading.
#[test]
fn model_attestation_relay_rewrite_and_grading_exclusion() {
    use spawn_core::cost_reconcile::{
        AttestationKind, SignedProviderReceipt, sign_provider_receipt, verify_provider_receipt,
    };
    use spawn_core::grading::TaskDifficulty;
    use spawn_postgres::ReconciliationQuery;

    let (store, _schema) = store("cost_733_attest");
    let now = store.database_now_ms().expect("now");
    let mission = setup_preset_733(&store);
    let (task_ok, w_ok) = assign_preset_733(&store, mission, "ok", "Clean model");
    let (task_relay, w_relay) = assign_preset_733(&store, mission, "relay", "Relay rewritten");

    started_with_model(&store, &w_ok, 1, "claude-opus-5-5");
    started_with_model(&store, &w_relay, 2, "claude-opus-5-5");
    usage(
        &store,
        &w_ok,
        1,
        ("msg-ok", "claude-opus-5-5", now),
        [1_000_000, 0, 0, 0],
    );
    usage(
        &store,
        &w_relay,
        2,
        ("msg-relay", "relay-proxy-rewritten", now + 1),
        [1_000_000, 0, 0, 0],
    );
    let p = json!({"claude-opus-5-5": {"input": 5, "output": 25, "cache_write": 6.25, "cache_read": 0.5}});
    assert_eq!(store.cost_record(&p).expect("fold"), 2);

    let key = b"trusted-provider-key";
    let mut receipt = SignedProviderReceipt {
        usage_source: "claude".into(),
        message_id: "msg-ok".into(),
        attested_model: "claude-opus-5-5".into(),
        provider_receipt_id: "rcpt-001".into(),
        issued_at_ms: now,
        kind: AttestationKind::Signature {},
        signature_hex: "00".repeat(32),
    };
    assert!(verify_provider_receipt(&receipt, key).is_err());
    receipt.signature_hex = sign_provider_receipt(&receipt, key);
    let verified = verify_provider_receipt(&receipt, key).expect("verified");
    assert!(store.cost_attest_verified(&verified).expect("attest"));

    let rec = store
        .cost_reconciliation(now - DAY_MS, now + 10_000, &ReconciliationQuery::default())
        .expect("rec");
    let ok_row = entry(&rec, "executions", "task_id", &json!(task_ok));
    let relay_row = entry(&rec, "executions", "task_id", &json!(task_relay));
    assert_eq!(
        (
            &ok_row["requested_model"],
            &ok_row["reported_model"],
            &ok_row["attested_model"],
            &ok_row["model_mismatch"]
        ),
        (
            &json!("claude-opus-5-5"),
            &json!("claude-opus-5-5"),
            &json!("claude-opus-5-5"),
            &json!(false)
        )
    );
    assert_eq!(
        (
            &relay_row["requested_model"],
            &relay_row["reported_model"],
            &relay_row["attested_model"]
        ),
        (
            &json!("claude-opus-5-5"),
            &json!("relay-proxy-rewritten"),
            &Value::Null
        )
    );
    assert_eq!(
        (&relay_row["model_mismatch"], &relay_row["grading_excluded"]),
        (&json!(true), &json!(true))
    );
    assert!(
        relay_row.get("inferred_vendor").is_none() && relay_row.get("inferred_provider").is_none()
    );

    reviewed(&store, task_ok, 10, true);
    reviewed(&store, task_relay, 11, true);
    let outcomes = store
        .grading_outcomes("p-733", TaskDifficulty::L2, 0)
        .expect("outcomes");
    assert_eq!(
        outcomes.len(),
        1,
        "relay-conflict task excluded from grading"
    );
    assert_eq!(outcomes[0].task_id, task_ok);
    let pv5 = store.grading_pv5_samples().expect("pv5");
    assert_eq!((pv5.len(), pv5[0].total), (1, 1));
}

fn append_usage_source(
    store: &PostgresStore,
    worker: &Worker,
    exec: u64,
    source: Source,
    key: &str,
    (id, at_ms, input): (&str, i64, u64),
) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(&worker.agent).expect("agent"),
            session_id: SessionId::new(&worker.session).expect("session"),
            execution_id: Some(ExecutionId::for_command(CommandId(exec))),
            source,
            source_event_id: Some(key.into()),
            kind: EventKind::ModelUsage {
                message_id: id.into(),
                model: "model-x".into(),
                at_ms,
                input_tokens: input,
                output_tokens: 0,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
            },
        })
        .expect("append usage");
}

fn end_exec(store: &PostgresStore, worker: &Worker, exec: u64) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(&worker.agent).expect("agent"),
            session_id: SessionId::new(&worker.session).expect("session"),
            execution_id: Some(ExecutionId::for_command(CommandId(exec))),
            source: Source::Bridge,
            source_event_id: Some(format!("end-{exec}")),
            kind: EventKind::ExecutionEnded {
                exit_code: Some(0),
                cause: EndCause::Exited,
                signal: None,
                evidence: None,
            },
        })
        .expect("end exec");
}

/// Issue #733 (2): global message_id dedup, first-execution attribution, and
/// larger-usage updates hold across 2 executions replaying the same session
/// 3 rounds each; derived allocation is reversible without mutating the ledger;
/// cross-source same `message_id` is isolated.
#[test]
fn replay_2x3_reversible_allocation_and_cross_source_isolation() {
    use spawn_core::cost_reconcile::AllocationBasis;
    use spawn_postgres::ReconciliationQuery;

    let (store, schema) = store("cost_733_replay_iso");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    for round in 0..3u64 {
        let m1_in = if round == 0 { 100_000 } else { 200_000 };
        usage(&store, &worker, 1, ("m1", "model-x", now), [m1_in, 0, 0, 0]);
        usage(
            &store,
            &worker,
            1,
            ("m2", "model-x", now + 1),
            [100_000, 0, 0, 0],
        );
        store.cost_record(&prices(10.0)).expect("fold exec 1");
    }
    end_exec(&store, &worker, 1);
    started(&store, &worker, 2);
    for round in 0..3u64 {
        for (id, at, inp) in [("m1", now, 150_000), ("m2", now + 1, 100_000)] {
            let key = format!("replay-e2-r{round}-{id}");
            append_usage_source(&store, &worker, 2, Source::Claude, &key, (id, at, inp));
        }
        store.cost_record(&prices(10.0)).expect("fold exec 2");
    }
    let mut db = admin(&schema);
    let count = |db: &mut postgres::Client| -> i64 {
        db.query_one("select count(*) from spawn_cost_messages", &[])
            .expect("c")
            .get(0)
    };
    let rows: Vec<(String, String, i64)> = db
        .query("select usage_source, execution_id, input_tokens from spawn_cost_messages order by usage_source, message_id", &[])
        .expect("rows")
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("claude".into(), "exec_1".into(), 200_000),
            ("claude".into(), "exec_1".into(), 100_000)
        ]
    );

    // Cross-source same message_id (`m1` under Source::Usage) stays isolated.
    append_usage_source(
        &store,
        &worker,
        3,
        Source::Usage,
        "remote-m1",
        ("m1", now + 2, 500_000),
    );
    assert_eq!(store.cost_record(&prices(10.0)).expect("fold remote"), 1);
    assert_eq!(count(&mut db), 3);

    // Reversible derived allocation: apply bill -> allocate -> revert to None & rollback bill.
    let bill = usd_bill(
        "provider-api",
        "inv-rev-1",
        "_total",
        "16.00",
        (now - 1000, now + 10_000),
        now + 5,
    );
    store.cost_bill_import(&[bill]).expect("import bill");
    let allocated = store
        .cost_reconciliation(now - DAY_MS, now + 10_000, &ReconciliationQuery::default())
        .expect("alloc");
    near(
        &entry(&allocated, "executions", "execution", &json!("exec_1"))["allocated_actual_usd"],
        6.0,
        "exec_1 gets 3/8 of $16",
    );
    let none_q = ReconciliationQuery {
        allocation: AllocationBasis::None {},
        ..ReconciliationQuery::default()
    };
    let reverted = store
        .cost_reconciliation(now - DAY_MS, now + 10_000, &none_q)
        .expect("reverted");
    assert_eq!(
        entry(&reverted, "executions", "execution", &json!("exec_1"))["allocated_actual_usd"],
        Value::Null
    );
    assert_eq!(
        store
            .cost_bill_rollback("provider-api", "inv-rev-1")
            .expect("rb")
            .deleted,
        1
    );
    assert_eq!(count(&mut db), 3);
}

fn reader_store(schema: &str) -> PostgresStore {
    let url =
        spawn_postgres::role_url_with_passfile(&common::schema_url(schema), "spawn_reader", None)
            .expect("reader url");
    PostgresStore::connect_with_options(&url, &spawn_postgres::ConnectOptions::default())
        .expect("reader")
}

fn assert_reader_reconciled(
    schema: &str,
    now: i64,
    api_lines: &[spawn_core::cost_reconcile::BillLine],
) {
    let reader = reader_store(schema);
    let q = spawn_postgres::ReconciliationQuery::default();
    let reconciled = reader
        .cost_reconciliation(now - DAY_MS, now + 10_000, &q)
        .expect("reconcile");
    assert_eq!(reconciled["summary"]["status"], json!("reconciled"));
    near(&reconciled["summary"]["estimated_usd"], 10.0, "estimated");
    near(&reconciled["summary"]["actual_usd"], 12.0, "actual");
    near(&reconciled["summary"]["delta_usd"], 2.0, "delta");
    assert_eq!(
        entry(&reconciled, "executions", "execution", &json!("exec_1"))["attested_model"],
        json!("model-x")
    );
    assert!(reader.cost_bill_import(api_lines).is_err());
    assert!(
        reader
            .cost_bill_rollback("provider-api", "inv-usd-2")
            .is_err()
    );
    assert!(reader.cost_fx_set("EUR", now, "1.2", "ecb", None).is_err());
}

/// Issue #733 (3): sanitized CSV and JSON bill reconciliation preserves
/// provenance fields, computes estimated vs actual vs delta, is idempotent on
/// duplicate import, marks unreconciled when bill or FX rate is missing, and
/// enforces owner-only writes vs reader-allowed reads.
#[test]
fn bill_reconciliation_csv_and_api_idempotent_fx_and_unreconciled_states() {
    use spawn_core::cost_reconcile::{parse_bill_csv, parse_bill_json};
    use spawn_postgres::ReconciliationQuery;

    let (store, schema) = store("cost_733_bill");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("m-bill", "model-x", now),
        [1_000_000, 0, 0, 0],
    );
    store.cost_record(&prices(10.0)).expect("fold");
    let q = ReconciliationQuery::default();
    let rec = |s: &PostgresStore| {
        s.cost_reconciliation(now - DAY_MS, now + 10_000, &q)
            .expect("rec")
    };

    let no_bill = rec(&store);
    assert_eq!(no_bill["summary"]["status"], json!("unreconciled_no_bill"));
    assert_eq!(no_bill["summary"]["actual_usd"], Value::Null);
    assert_eq!(no_bill["summary"]["delta_usd"], Value::Null);

    let csv = format!(
        "source,document_id,line_key,currency,amount,period_start_ms,period_end_ms,ingested_at_ms,model,message_id\n\
         provider-csv,inv-eur-1,l1,EUR,10.00,{},{},{},model-x,m-bill\n",
        now - 1000,
        now + 5000,
        now + 10
    );
    let csv_lines = parse_bill_csv(&csv, now + 10).expect("csv");
    let first = store.cost_bill_import(&csv_lines).expect("import 1");
    assert_eq!(
        (first.inserted, first.skipped_duplicate, first.attested),
        (1, 0, 1)
    );
    assert_eq!(
        store
            .cost_bill_import(&csv_lines)
            .expect("dup")
            .skipped_duplicate,
        1
    );

    let missing_fx = rec(&store);
    assert_eq!(
        missing_fx["summary"]["status"],
        json!("unreconciled_missing_fx")
    );
    assert_eq!(
        missing_fx["summary"]["unreconciled_reasons"],
        json!(["missing_fx:EUR"])
    );
    let doc = &missing_fx["documents"][0];
    assert_eq!(doc["source"], json!("provider-csv"));
    assert_eq!(doc["document_id"], json!("inv-eur-1"));
    assert_eq!(doc["currency"], json!("EUR"));
    assert_eq!(doc["ingested_at_ms"], json!(now + 10));

    store
        .cost_fx_set("EUR", now, "1.15", "ecb", Some(now + 20))
        .expect("fx");
    let json_bill = format!(
        r#"{{"source":"provider-api","document_id":"inv-usd-2","currency":"USD","period_start_ms":{},"period_end_ms":{},"ingested_at_ms":{},"lines":[{{"line_key":"l1","amount":"0.50"}}]}}"#,
        now - 1000,
        now + 5000,
        now + 25
    );
    let api_lines = parse_bill_json(&json_bill, now + 25).expect("json");
    assert_eq!(store.cost_bill_import(&api_lines).expect("api").inserted, 1);
    assert_eq!(
        store
            .cost_bill_import(&api_lines)
            .expect("dup")
            .skipped_duplicate,
        1
    );
    assert_reader_reconciled(&schema, now, &api_lines);
}

/// Issue #733 (4a & 4b): concurrent writes during fixed-watermark recomputation
/// leave the watermarked result byte-identical, and reconciliation survives
/// PostgreSQL backup (`pg_dump`) and restore (`psql`) cleanly.
#[test]
fn fixed_watermark_concurrent_writes_and_backup_restore_reconciliation() {
    use spawn_postgres::ReconciliationQuery;

    let (store, schema) = store("cost_733_wm_backup");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("m-wm-0", "model-x", now),
        [1_000_000, 0, 0, 0],
    );
    store.cost_record(&prices(5.0)).expect("fold 0");
    let mut b0 = usd_bill(
        "api",
        "doc-wm-0",
        "l1",
        "5.25",
        (now - 1000, now + 60_000),
        now,
    );
    b0.model = Some("model-x".into());
    b0.usage_source = Some("claude".into());
    b0.message_id = Some("m-wm-0".into());
    store.cost_bill_import(&[b0]).expect("bill 0");

    let wm = store.cost_watermark().expect("watermark");
    let query = ReconciliationQuery {
        watermark_event_id: Some(wm.event_id),
        watermark_ms: Some(wm.as_of_ms),
        ..ReconciliationQuery::default()
    };
    let baseline = store
        .cost_reconciliation(now - DAY_MS, now + 60_000, &query)
        .expect("baseline");

    let writer_url = common::schema_url(&schema);
    let (writer_agent, writer_session) = (worker.agent.clone(), worker.session.clone());
    let writer = std::thread::spawn(move || {
        let s = PostgresStore::connect_with_options(
            &writer_url,
            &spawn_postgres::ConnectOptions::default(),
        )
        .expect("writer");
        for i in 1..=6i64 {
            let _ = s.append(NewEvent {
                agent_id: AgentId::new(&writer_agent).expect("a"),
                session_id: SessionId::new(&writer_session).expect("s"),
                execution_id: Some(ExecutionId::for_command(CommandId(1))),
                source: Source::Claude,
                source_event_id: Some(format!("conc-{i}")),
                kind: EventKind::ModelUsage {
                    message_id: format!("m-conc-{i}"),
                    model: "model-x".into(),
                    at_ms: now + i,
                    input_tokens: 1_000_000,
                    output_tokens: 0,
                    cache_write_tokens: 0,
                    cache_read_tokens: 0,
                },
            });
            let _ = s.cost_record(&prices(5.0));
            let _ = s.cost_bill_import(&[usd_bill(
                "api",
                &format!("doc-conc-{i}"),
                "l1",
                "5.00",
                (now - 1000, now + 60_000),
                wm.as_of_ms + 100 + i,
            )]);
        }
    });
    for _ in 0..8 {
        assert_eq!(
            store
                .cost_reconciliation(now - DAY_MS, now + 60_000, &query)
                .expect("recompute"),
            baseline
        );
    }
    writer.join().expect("writer join");
    assert_eq!(
        store
            .cost_reconciliation(now - DAY_MS, now + 60_000, &query)
            .expect("after"),
        baseline
    );

    let (restored_store, _restored_guard) = restore_schema_from_dump(&schema);
    let restored_rec = restored_store
        .cost_reconciliation(now - DAY_MS, now + 60_000, &query)
        .expect("restored");
    assert_eq!(
        restored_rec, baseline,
        "backup/restore reconciliation matches byte-for-byte"
    );
}

fn seed_timeout_retry_chain(db: &mut postgres::Client, mission: i64, task: i64, now: i64) {
    db.execute(
        "insert into spawn_remote_jobs
             (job_id, kind, state, mission_id, task_id, spec, cost, enqueued_at_ms,
              finished_at_ms, exit_code, attempts, result)
         values ('job-733-t1', 'agent', 'dead_letter', $1, $2,
                 '{\"inputs\":{\"model\":\"claude-opus-5-5\"}}'::jsonb,
                 '{\"charge_uncertain\":true}'::jsonb, $3, $4, 124, 1,
                 '{\"reason\":\"request_timeout\"}'::jsonb)",
        &[&mission, &task, &(now - 120_000), &(now - 60_000)],
    )
    .expect("job 1");
    db.execute(
        "insert into spawn_remote_jobs
             (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms,
              finished_at_ms, exit_code, attempts)
         values ('job-733-t2', 'agent', 'completed', $1, $2,
                 '{\"inputs\":{\"model\":\"claude-opus-5-5\"}}'::jsonb, $3, $4, 0, 2)",
        &[&mission, &task, &(now - 50_000), &(now - 10_000)],
    )
    .expect("job 2");
    db.execute(
        "insert into spawn_cost_messages
             (usage_source, message_id, execution_id, agent_id, session_id, task_id, mission_id,
              model, at_ms, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens,
              usd, rates, event_id, event_at_ms, recorded_at_ms, requested_model, first_event_id)
         values ('usage', 'm-retry-2', 'exec_job-733-t2', 'agent_term', 'session_term', $1, $2,
                 'claude-opus-5-5', $3, 1000000, 0, 0, 0, 5,
                 '{\"input\":5,\"output\":25,\"cache_write\":6.25,\"cache_read\":0.5}'::jsonb,
                 1, $3, $3, 'claude-opus-5-5', 1)",
        &[&task, &mission, &(now - 20_000)],
    )
    .expect("msg 2");
}

/// Issue #733 (4c): when a request times out with possible charge and retries
/// along the attempt chain, both attempts flag `potential_duplicate_charge`
/// while real bills are never auto-reversed.
#[test]
fn timeout_possible_charge_flags_duplicate_charge_chain_without_auto_reversal() {
    use spawn_postgres::ReconciliationQuery;

    let (store, schema) = store("cost_733_dup_charge");
    let (mission, task, _worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    let mut db = admin(&schema);
    seed_timeout_retry_chain(&mut db, mission, task, now);

    let mut l1 = usd_bill(
        "provider-api",
        "inv-dup-1",
        "att-1",
        "5.00",
        (now - 180_000, now + 10_000),
        now,
    );
    l1.execution_id = Some("exec_job-733-t1".into());
    let mut l2 = usd_bill(
        "provider-api",
        "inv-dup-1",
        "att-2",
        "5.00",
        (now - 180_000, now + 10_000),
        now,
    );
    l2.execution_id = Some("exec_job-733-t2".into());
    store.cost_bill_import(&[l1, l2]).expect("import bill");

    let rec = store
        .cost_reconciliation(
            now - DAY_MS,
            now + 10_000,
            &ReconciliationQuery {
                task_id: Some(task),
                ..ReconciliationQuery::default()
            },
        )
        .expect("reconcile task");
    assert_eq!(rec["summary"]["auto_reversed"], json!(false));
    assert_eq!(rec["summary"]["potential_duplicate_charges"], json!(2));
    near(
        &rec["summary"]["actual_usd"],
        10.0,
        "real bill is never auto-reversed",
    );
    near(
        &rec["summary"]["estimated_usd"],
        5.0,
        "estimated reflects recorded attempt",
    );
    near(
        &rec["summary"]["delta_usd"],
        5.0,
        "delta highlights the extra $5 charge",
    );

    for exec_id in ["exec_job-733-t1", "exec_job-733-t2"] {
        let row = entry(&rec, "executions", "execution", &json!(exec_id));
        assert_eq!(row["potential_duplicate_charge"], json!(true));
        assert_eq!(
            row["duplicate_charge_reason"],
            json!("timeout_possible_charge_retry")
        );
        assert_eq!(row["auto_reversed"], json!(false));
        assert_eq!(
            row["duplicate_charge_chain"],
            json!(["exec_job-733-t1", "exec_job-733-t2"])
        );
    }
}

#[test]
fn agy_alias_and_effort_suffix_parity_between_sql_and_core() {
    let (store, schema) = store("cost_reconcile_agy_alias");
    let mut client = admin(&schema);
    let cases = [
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
            Some("gemini-4-hydrogen-high"),
            None,
            false,
        ),
        (
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-hydrogen-high"),
            Some("gemini-4-hydrogen"),
            false,
        ),
        (
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-carbon-high"),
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
            Some("gemini-pro-orchestrator-neon"),
            Some("claude-opus-5-5"),
            None,
            true,
        ),
        (
            Some("gemini-4-neon"),
            Some("gemini-4-hydrogen-high"),
            None,
            true,
        ),
        (
            None,
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-neon"),
            false,
        ),
        (
            Some("claude-opus-5-5"),
            Some("claude-sonnet-4-5"),
            None,
            true,
        ),
        (
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-neon-high"),
            Some("claude-opus-5-5"),
            true,
        ),
        (
            Some("\t\n \u{00a0}\u{3000}"),
            Some("gemini-4-neon"),
            None,
            false,
        ),
        (Some("-high"), Some("gemini-4-neon"), None, false),
        (Some("-20261128"), Some("gemini-4-neon"), None, false),
        (Some("-high-20261128"), Some("gemini-4-neon"), None, false),
        (Some("-20261128-high"), Some("gemini-4-neon"), None, false),
    ];
    for (req, rep, att, want) in cases {
        let sql: bool = client
            .query_one(
                "select spawn_cost_model_mismatch($1, $2, $3)",
                &[&req, &rep, &att],
            )
            .expect("sql mismatch")
            .get(0);
        assert_eq!(sql, want, "SQL mismatch for ({req:?}, {rep:?}, {att:?})");
    }
    drop(store);
}
