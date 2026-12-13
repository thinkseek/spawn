//! What model calls cost (objective 041): the cost step folds the Bridge's
//! `model.usage` events into one row per message (`spawn_cost_record`),
//! once whatever repeats it, with its largest usage at its earliest time,
//! for the task its agent held then, priced when it is recorded; the window
//! and the daily budgets are read from those rows.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use serde_json::{Value, json};
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::port::EventLog;
use spawn_postgres::{
    ArchiveCounted, ArchiveFile, ArchiveState, ArchivedMessage, Listener, PostgresStore,
    SessionFile, SessionMessage,
};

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

/// One transcript line's usage, keyed as the Bridge keys it.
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

fn usd(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

fn near(actual: &Value, expected: f64, what: &str) {
    assert!(
        (usd(actual) - expected).abs() < 1e-9,
        "{what}: {actual}, expected {expected}"
    );
}

fn entry<'a>(answer: &'a Value, list: &str, key: &str, id: &Value) -> &'a Value {
    answer[list]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| &row[key] == id))
        .unwrap_or_else(|| panic!("no {key} {id} in {list}: {answer}"))
}

/// A mission with one ephemeral worker's task: the mission, the task and
/// the worker's names (`spawn_task_assign`).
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

#[test]
fn each_message_counts_once_for_its_task_priced_when_recorded() {
    let (store, _schema) = store("cost_record");
    let (mission, task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    let lines: [(&str, &str, i64, [u64; 4]); 5] = [
        // Two lines of one message (the same usage: one event), and a later
        // line whose usage grew: the message counts its largest usage, once.
        ("msg_1", "model-x", now, [1000, 2000, 10_000, 50_000]),
        ("msg_1", "model-x", now, [1000, 2000, 10_000, 50_000]),
        ("msg_1", "model-x", now + 5, [1000, 4000, 10_000, 50_000]),
        // Timed three days ago, before the task was assigned: the task's.
        ("msg_2", "model-x", now - 3 * DAY_MS, [1_000_000, 0, 0, 0]),
        // A model with no price: its tokens, no cost.
        ("msg_3", "model-z", now, [5000, 500, 0, 0]),
    ];
    for (id, model, at, counts) in lines {
        usage(&store, &worker, 1, (id, model, at), counts);
    }
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 3);
    // Read again, and again at other prices: nothing changes.
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 0);
    assert_eq!(store.cost_record(&prices(6.0)).expect("record"), 0);

    let week = store
        .cost_window(now - 7 * DAY_MS, now + 1000)
        .expect("window");
    // msg_1: 1000*3 + 4000*15 + 10000*3.75 + 50000*0.3 = $0.1155; msg_2 $3.
    near(&week["total"]["usd"], 3.1155, "the week's total");
    assert_eq!(
        week["total"]["tokens"],
        json!({"input": 1_006_000, "output": 4500, "cache_write": 10_000, "cache_read": 50_000})
    );
    assert_eq!(week["total"]["unpriced_tokens"], 5500);
    let by_task = entry(&week, "tasks", "task", &json!(task));
    near(
        &by_task["usd"],
        3.1155,
        "the task, the early message included",
    );
    assert_eq!(by_task["mission"], mission);
    let by_mission = entry(&week, "missions", "mission", &json!(mission));
    near(&by_mission["usd"], 3.1155, "the mission");
    let by_agent = entry(&week, "agents", "agent", &json!(worker.agent));
    near(&by_agent["usd"], 3.1155, "the agent");
    let z = entry(&week, "models", "model", &json!("model-z"));
    assert_eq!(z["usd"], Value::Null, "an unpriced model has no cost: {z}");
    let execution = entry(&week, "executions", "execution", &json!("exec_1"));
    assert_eq!(execution["task"], task);
    assert_eq!(execution["unpriced_tokens"], 5500);

    let day = store.cost_window(now - DAY_MS, now + 1000).expect("window");
    near(
        &day["total"]["usd"],
        0.1155,
        "the day leaves out the early message",
    );

    // New spending is priced at the prices of its recording.
    usage(
        &store,
        &worker,
        1,
        ("msg_4", "model-x", now + 10),
        [100_000, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(6.0)).expect("record"), 1);
    let day = store.cost_window(now - DAY_MS, now + 1000).expect("window");
    near(&day["total"]["usd"], 0.7155, "msg_4 at $6 a million");
}

#[test]
fn each_model_row_says_how_many_of_its_tokens_have_no_price() {
    let (store, _schema) = store("cost_models_unpriced");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_x", "model-x", now),
        [100_000, 10_000, 0, 0],
    );
    usage(
        &store,
        &worker,
        1,
        ("msg_z1", "model-z", now),
        [200_000, 20_000, 1, 2],
    );
    usage(
        &store,
        &worker,
        1,
        ("msg_z2", "model-z", now),
        [50_000, 5000, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 3);

    let day = store.cost_window(now - DAY_MS, now + 1000).expect("window");
    let x = entry(&day, "models", "model", &json!("model-x"));
    near(&x["usd"], 0.45, "model-x");
    assert_eq!(x["unpriced_tokens"], 0, "a priced model: {x}");
    let z = entry(&day, "models", "model", &json!("model-z"));
    assert_eq!(z["usd"], Value::Null, "{z}");
    assert_eq!(z["unpriced_tokens"], 275_003, "all four counts: {z}");
    assert_eq!(day["total"]["unpriced_tokens"], 275_003);
    // An execution's models carry theirs too.
    let execution = entry(&day, "executions", "execution", &json!("exec_1"));
    let by_model = entry(execution, "models", "model", &json!("model-z"));
    assert_eq!(by_model["unpriced_tokens"], 275_003, "{execution}");
    let by_model = entry(execution, "models", "model", &json!("model-x"));
    assert_eq!(by_model["unpriced_tokens"], 0, "{execution}");
}

/// P30: each execution's models, grouped once and joined (no longer a
/// subquery per execution): the whole `executions` list over several
/// executions and models, priced and unpriced, pinned as the window gave it
/// before the change.
#[test]
fn every_executions_models_are_its_own_in_the_window() {
    let (store, _schema) = store("cost_execution_models");
    let (_mission, task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    let lines: [(u64, &str, &str, [u64; 4]); 6] = [
        (1, "m1", "model-x", [100_000, 10_000, 0, 0]),
        (1, "m2", "model-x", [0, 20_000, 0, 0]),
        (1, "m3", "model-y", [1_000_000, 0, 0, 0]),
        (1, "m4", "model-z", [1000, 100, 0, 0]),
        (2, "m5", "model-x", [0, 0, 0, 1_000_000]),
        (3, "m6", "model-z", [10, 0, 0, 0]),
    ];
    // One session runs one execution at a time: each ends before the next.
    for execution in 1..=3 {
        started(&store, &worker, execution);
        for (_, id, model, counts) in lines.iter().filter(|line| line.0 == execution) {
            usage(&store, &worker, execution, (id, model, now), *counts);
        }
        store
            .append(NewEvent {
                agent_id: AgentId::new(&worker.agent).expect("valid agent"),
                session_id: SessionId::new(&worker.session).expect("valid session"),
                execution_id: Some(ExecutionId::for_command(CommandId(execution))),
                source: Source::Bridge,
                source_event_id: Some(format!("end-{execution}")),
                kind: EventKind::ExecutionEnded {
                    cause: EndCause::Stopped,
                    exit_code: None,
                    signal: None,
                    evidence: None,
                },
            })
            .expect("end");
    }
    let prices = json!({
        "model-x": {"input": 3, "output": 15, "cache_write": 3.75, "cache_read": 0.3},
        "model-y": {"input": 1, "output": 5, "cache_write": 1.25, "cache_read": 0.1},
    });
    assert_eq!(store.cost_record(&prices).expect("record"), 6);
    let day = store.cost_window(now - DAY_MS, now + 1000).expect("window");
    let tokens = |input: u64, output: u64, cache_write: u64, cache_read: u64| json!({"input": input, "output": output, "cache_write": cache_write, "cache_read": cache_read});
    let model = |name: &str, usd: Value, tokens: Value, unpriced: u64| json!({"model": name, "usd": usd, "tokens": tokens, "unpriced_tokens": unpriced});
    let execution = |id: &str, usd: Value, tokens: Value, unpriced: u64, models: Vec<Value>| {
        json!({"execution": id, "agent": worker.agent, "task": task, "usd": usd,
               "tokens": tokens, "unpriced_tokens": unpriced, "models": models})
    };
    assert_eq!(
        day["executions"],
        json!([
            execution(
                "exec_1",
                json!(1.75),
                tokens(1_101_000, 30_100, 0, 0),
                1100,
                vec![
                    model("model-y", json!(1.0), tokens(1_000_000, 0, 0, 0), 0),
                    model("model-x", json!(0.75), tokens(100_000, 30_000, 0, 0), 0),
                    model("model-z", Value::Null, tokens(1000, 100, 0, 0), 1100),
                ],
            ),
            execution(
                "exec_2",
                json!(0.3),
                tokens(0, 0, 0, 1_000_000),
                0,
                vec![model("model-x", json!(0.3), tokens(0, 0, 0, 1_000_000), 0)],
            ),
            execution(
                "exec_3",
                json!(0),
                tokens(10, 0, 0, 0),
                10,
                vec![model("model-z", Value::Null, tokens(10, 0, 0, 0), 10)],
            ),
        ]),
        "{day}"
    );
}

#[test]
fn a_daily_budget_is_an_amount_above_zero_read_with_the_days_spend() {
    let (store, _schema) = store("cost_budget");
    let (mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_1", "model-x", now),
        [100_000, 10_000, 0, 0],
    );
    store.cost_record(&prices(3.0)).expect("record");
    let budget = |usd: Value| {
        store.mission_configure(
            mission,
            None,
            "review",
            Some(&json!({"daily_usd": usd})),
            None,
            &[],
        )
    };
    assert!(budget(json!(0)).is_err(), "a budget of $0 is refused");
    assert!(budget(json!("1")).is_err(), "a budget is a number");
    budget(json!(0.5)).expect("configure");
    let budgets = store.cost_budgets(now - 1000, now + 1000).expect("budgets");
    assert_eq!(budgets[0]["mission"], mission);
    near(&budgets[0]["budget_usd"], 0.5, "the budget");
    near(&budgets[0]["spent_usd"], 0.45, "the day's spend");
    // Before the day: nothing spent.
    let earlier = store.cost_budgets(now - 2000, now - 1000).expect("budgets");
    near(&earlier[0]["spent_usd"], 0.0, "no spend before the message");
}

fn archived(agent: &str, id: &str, model: &str, at_ms: i64, input: i64) -> ArchivedMessage {
    ArchivedMessage {
        agent_id: agent.to_string(),
        message_id: id.to_string(),
        model: model.to_string(),
        at_ms,
        input,
        output: 0,
        cache_write: 0,
        cache_read: 0,
    }
}

/// Objective 048: an archived message counts for its agent's execution and
/// task at its time (one timed before the task, the task held when the
/// execution started), once; one the record holds keeps what it holds; one
/// of an agent with no execution is not counted. The answer says since when
/// the record counts.
#[test]
fn an_archived_message_counts_once_for_the_task_its_agent_held() {
    let (store, _schema) = store("cost_archive");
    let (mission, task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    assert_eq!(
        store.cost_window(now - DAY_MS, now + 1000).expect("window")["counted_since_ms"],
        Value::Null,
        "nothing counted"
    );
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_live", "model-x", now),
        [100, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 1);

    let messages = [
        // Eleven days ago, before the task and the execution: the agent's
        // first execution, the task held when it started.
        archived(
            &worker.agent,
            "msg_old",
            "model-x",
            now - 11 * DAY_MS,
            1_000_000,
        ),
        archived(&worker.agent, "msg_new", "model-x", now + 1, 2_000_000),
        // Held already: it keeps what it holds.
        archived(&worker.agent, "msg_live", "model-x", now - DAY_MS, 9_999),
        archived("agent_nobody_9", "msg_stray", "model-x", now, 5),
    ];
    let counted = store
        .cost_archive_record(&prices(3.0), &messages)
        .expect("archive");
    assert_eq!(
        counted,
        ArchiveCounted {
            counted: 2,
            unplaced: 1
        }
    );
    assert_eq!(
        store
            .cost_archive_record(&prices(6.0), &messages)
            .expect("again"),
        ArchiveCounted {
            counted: 0,
            unplaced: 1
        },
        "again adds nothing"
    );

    let month = store
        .cost_window(now - 30 * DAY_MS, now + 1000)
        .expect("window");
    near(&month["total"]["usd"], 9.0003, "$3 + $6 + the live $0.0003");
    near(
        &entry(&month, "tasks", "task", &json!(task))["usd"],
        9.0003,
        "every message the task's",
    );
    near(
        &entry(&month, "missions", "mission", &json!(mission))["usd"],
        9.0003,
        "and its mission's",
    );
    let execution = entry(&month, "executions", "execution", &json!("exec_1"));
    assert_eq!(execution["task"], task);
    assert_eq!(month["counted_since_ms"], now - 11 * DAY_MS);
    assert_eq!(
        store.cost_window(now - DAY_MS, now + 1000).expect("window")["counted_since_ms"],
        now - 11 * DAY_MS,
        "whatever the window"
    );
    let live = entry(&month, "agents", "agent", &json!(worker.agent));
    assert_eq!(live["tokens"]["input"], 3_000_100, "msg_live as it was");
}

/// The marks of an agent's archive files are replaced whole; the reader
/// may not record an archived message.
#[test]
fn an_agents_archive_marks_are_replaced_whole_and_owner_only() {
    let (store, schema) = store("cost_archive_marks");
    let agent = "agent_worker_w1_1";
    // The marks of an agent's files, replaced whole.
    let file = |name: &str, length: i64| ArchiveFile {
        file: name.to_string(),
        length,
        modified_ms: 7,
    };
    store
        .cost_archive_mark(agent, &[file("a.jsonl", 1), file("a.1.jsonl", 2)])
        .expect("mark");
    store
        .cost_archive_mark(agent, &[file("a.jsonl", 3)])
        .expect("mark");
    assert_eq!(
        store.cost_archive_files(agent).expect("marks"),
        vec![file("a.jsonl", 3)]
    );
    assert!(
        store
            .cost_archive_files("agent_other")
            .expect("marks")
            .is_empty()
    );

    let mut reader = common::as_login(&schema, "spawn_reader");
    let refused = reader
        .query_one(
            "select spawn_cost_archive_record('{}'::jsonb, '[]'::jsonb)",
            &[],
        )
        .expect_err("the reader may not record");
    assert!(
        refused.code() == Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
        "{refused}"
    );
}

/// PR #313 round 3: a fold that changed the record says so as it commits,
/// on `spawn_cost` with its schema (`/api/hardware`'s tokens and dollars
/// read the record, and serve's stream tells the pages: its `cost` frame);
/// a fold that changed nothing says nothing, and so for the archive's part.
/// Another schema's notifications (other tests share the database) are not
/// this schema's.
#[test]
fn a_fold_that_changed_the_record_notifies_its_schema_and_one_that_did_not_is_silent() {
    let (store, schema) = store("cost_notify");
    let mut listener = store.listen_with_cost().expect("listen");
    // ADR-003 Finding 5: the bounded `hear` API collapses a pass's matching
    // cost notices to one `cost_changed` flag. Count the passes that see this
    // schema's flag over the window; other schemas' folds and `spawn_events`
    // noise set neither the cost flag nor this count.
    let cost_signals = |listener: &mut Listener, within: std::time::Duration| -> usize {
        let deadline = std::time::Instant::now() + within;
        let mut signals = 0;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            let timeout = (deadline - now).min(std::time::Duration::from_millis(50));
            let wake = listener.hear(timeout, schema.name()).expect("hear");
            if wake.cost_changed {
                signals += 1;
            }
        }
        signals
    };
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_1", "model-x", now),
        [10, 20, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 1);
    assert_eq!(
        cost_signals(&mut listener, std::time::Duration::from_secs(2)),
        1,
        "the fold that recorded a message says so once"
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("again"), 0);
    assert_eq!(
        cost_signals(&mut listener, std::time::Duration::from_millis(500)),
        0,
        "a fold that changed nothing is silent"
    );
    let messages = [archived(
        &worker.agent,
        "msg_old",
        "model-x",
        now - DAY_MS,
        7,
    )];
    assert_eq!(
        store
            .cost_archive_record(&prices(3.0), &messages)
            .expect("archive")
            .counted,
        1
    );
    assert_eq!(
        cost_signals(&mut listener, std::time::Duration::from_secs(2)),
        1,
        "so does the archive's part when it added a message"
    );
    assert_eq!(
        store
            .cost_archive_record(&prices(3.0), &messages)
            .expect("archive again")
            .counted,
        0
    );
    assert_eq!(
        cost_signals(&mut listener, std::time::Duration::from_millis(500)),
        0,
        "and is silent when it added none"
    );
}

/// One control record at `at_ms`, written straight into the log (a record
/// the store has no call for: a task assigned again, a second landing).
fn control(client: &mut postgres::Client, at_ms: i64, record: &Value) {
    client
        .execute(
            "insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                                       kind, session_seq, recorded_at_ms)
             values ('agent_control', 'session_control', null, 'control', null,
                     jsonb_build_object('name', 'control.recorded',
                                        'detail', jsonb_build_object('record', $1::jsonb)),
                     (select coalesce(max(session_seq), 0) + 1 from spawn_events
                       where session_id = 'session_control'),
                     $2)",
            &[record, &at_ms],
        )
        .expect("write a control record");
}

/// A task of `mission` for worker `name` whose execution `execution` spent
/// `input` tokens of model-x at `at_ms`: the task and its worker.
fn spending_task(
    store: &PostgresStore,
    mission: i64,
    (name, execution): (&str, u64),
    (input, at_ms): (u64, i64),
) -> (i64, Worker) {
    let task = store
        .task_assign(mission, "ephemeral", name, "brief", "default")
        .expect("assign");
    let worker = Worker {
        agent: format!("agent_worker_{name}_{task}"),
        session: format!("session_worker_{name}_{task}"),
    };
    started(store, &worker, execution);
    let id = format!("msg_{execution}");
    usage(
        store,
        &worker,
        execution,
        (&id, "model-x", at_ms),
        [input, 0, 0, 0],
    );
    (task, worker)
}

/// `task` delivered by `command` and reported, then reviewed.
fn reviewed(store: &PostgresStore, task: i64, command: i64, accept: bool) {
    store.task_delivered(task, command).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    store
        .task_review(task, accept, "note", None)
        .expect("review");
}

#[test]
fn a_window_says_what_a_landing_cost_for_the_fleet_and_each_mission() {
    let (store, schema) = store("cost_landing");
    let mut client = admin(&schema);
    let since = store.database_now_ms().expect("now");

    // Mission A, without a gate: t1 sent back once, then accepted (a
    // landing), then assigned again and accepted again (still one landing).
    let a = store
        .mission_add("Work", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    let (t1, w1) = spending_task(&store, a, ("w1", 1), (100_000, since + 1));
    reviewed(&store, t1, 1, false);
    reviewed(&store, t1, 2, true);
    let now = store.database_now_ms().expect("now");
    control(
        &mut client,
        now,
        &json!({"type": "task.assigned", "id": t1, "mission_id": a, "kind": "ephemeral",
                "agent_id": w1.agent, "session_id": w1.session, "brief": "brief",
                "created_by": "human", "model": "default"}),
    );
    control(
        &mut client,
        now,
        &json!({"type": "task.reviewed", "id": t1, "accepted": true}),
    );
    // t2 of mission A landed just before the window: not counted.
    let t2 = store
        .task_assign(a, "ephemeral", "w2", "brief", "default")
        .expect("assign");
    control(
        &mut client,
        since - 1,
        &json!({"type": "task.landed", "id": t2, "from": "a", "to": "b"}),
    );
    // t3 of mission A is cancelled: it costs, it does not land.
    let (t3, _) = spending_task(&store, a, ("w3", 3), (20_000, since + 1));
    store.task_cancel(t3).expect("cancel");

    // Mission B, gated: an accepting review is not a landing (its gate
    // lands it), so it has dollars and no landing.
    let b = store
        .mission_add("Gated", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    store
        .mission_configure(
            b,
            Some("/controller/rsi/scenarios"),
            "review",
            None,
            None,
            &[],
        )
        .expect("configure");
    let (t4, _) = spending_task(&store, b, ("w4", 4), (50_000, since + 1));
    reviewed(&store, t4, 4, true);

    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 3);
    let until = store.database_now_ms().expect("now") + 1000;
    let window = store.cost_window(since, until).expect("window");
    near(&window["total"]["usd"], 0.51, "the window's dollars");
    assert_eq!(
        window["landed"],
        json!(1),
        "t1 once, not t2 nor t4: {window}"
    );
    near(&window["usd_per_landing"], 0.51, "the window's per landing");
    let by_a = entry(&window, "missions", "mission", &json!(a));
    assert_eq!(by_a["landed"], json!(1), "{by_a}");
    near(&by_a["usd_per_landing"], 0.36, "mission A: t1 and t3");
    let by_b = entry(&window, "missions", "mission", &json!(b));
    assert_eq!(by_b["landed"], json!(0), "{by_b}");
    assert_eq!(by_b["usd_per_landing"], Value::Null, "{by_b}");

    // Just before the window: t2 landed, nothing spent. After it, nothing
    // landed: null, not a figure.
    let before = store.cost_window(since - 10, since).expect("window");
    assert_eq!(
        before["landed"],
        json!(1),
        "t2's landing, just before: {before}"
    );
    near(&before["usd_per_landing"], 0.0, "no dollars in it over t2");
    let empty = store.cost_window(until, until + 1000).expect("window");
    assert_eq!(empty["landed"], json!(0));
    assert_eq!(empty["usd_per_landing"], Value::Null);
}

#[test]
fn a_summary_gives_the_windows_total_landings_and_cost_per_landing() {
    let (store, _schema) = store("cost_summary");
    let since = store.database_now_ms().expect("now");

    // Two missions, three executions, two models (one priced nowhere), an
    // execution with both models, a landing in one mission and not the
    // other, and a message after the window.
    let a = store
        .mission_add("Work", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    let (t1, w1) = spending_task(&store, a, ("w1", 1), (100_000, since + 1));
    usage(
        &store,
        &w1,
        1,
        ("msg_1z", "model-z", since + 2),
        [7000, 300, 20, 5],
    );
    reviewed(&store, t1, 1, true);
    let (t2, w2) = spending_task(&store, a, ("w2", 2), (40_000, since + 3));
    usage(
        &store,
        &w2,
        2,
        ("msg_2b", "model-x", since + 4),
        [1000, 2000, 3000, 4000],
    );
    store.task_cancel(t2).expect("cancel");
    let b = store
        .mission_add("Other", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    let (t3, w3) = spending_task(&store, b, ("w3", 3), (60_000, since + 5));
    reviewed(&store, t3, 3, true);
    let later = store.database_now_ms().expect("now") + 60_000;
    usage(&store, &w3, 3, ("msg_3l", "model-x", later), [9, 9, 9, 9]);
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 6);

    let until = store.database_now_ms().expect("now") + 1000;
    for (from, to, what) in [
        (since, until, "the window"),
        (since, later + 1, "with the later message"),
        (since + 3, until, "a part of it"),
        (until, until + 1000, "an empty window"),
    ] {
        let window = store.cost_window(from, to).expect("window");
        let summary = store.cost_summary(from, to).expect("summary");
        let expected = json!({
            "total": window["total"],
            "landed": window["landed"],
            "usd_per_landing": window["usd_per_landing"],
        });
        assert_eq!(summary, expected, "{what}: the window says {window}");
    }
    let window = store.cost_summary(since, until).expect("summary");
    assert_eq!(window["landed"], json!(2), "t1 and t3: {window}");
    assert!(
        usd(&window["total"]["unpriced_tokens"]) > 0.0,
        "model-z's tokens are unpriced: {window}"
    );
}

#[test]
fn a_trend_cuts_the_window_into_steps_each_with_its_dollars_and_unpriced_tokens() {
    const HOUR_MS: i64 = 3_600_000;
    let (store, _schema) = store("cost_trend");
    let (_mission, _task, worker) = one_task(&store);
    started(&store, &worker, 1);
    let since = store.database_now_ms().expect("now") - 4 * HOUR_MS;
    // A window of 3.5 hours in steps of an hour: four steps, the last half.
    let until = since + 3 * HOUR_MS + HOUR_MS / 2;
    let lines: [(&str, &str, i64, [u64; 4]); 6] = [
        ("before", "model-x", since - 1, [1_000_000, 0, 0, 0]),
        ("first", "model-x", since, [100_000, 0, 0, 0]),
        (
            "third_a",
            "model-x",
            since + 2 * HOUR_MS + 5,
            [200_000, 0, 0, 0],
        ),
        (
            "third_z",
            "model-z",
            since + 2 * HOUR_MS + 10,
            [7000, 300, 20, 5],
        ),
        ("last", "model-x", until - 1, [10_000, 0, 0, 0]),
        ("at_end", "model-x", until, [1_000_000, 0, 0, 0]),
    ];
    for (id, model, at, counts) in lines {
        usage(&store, &worker, 1, (id, model, at), counts);
    }
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 6);

    let trend = store.cost_trend(since, until, HOUR_MS).expect("trend");
    let steps = trend.as_array().expect("an array");
    assert_eq!(steps.len(), 4, "{trend}");
    for (step, (usd, unpriced), index) in [(0.3, 0), (0.0, 0), (0.6, 7325), (0.03, 0)]
        .into_iter()
        .zip(0_i64..)
        .zip(steps)
        .map(|((expected, index), step)| (step, expected, index))
    {
        assert_eq!(step["since_ms"], json!(since + index * HOUR_MS), "{trend}");
        near(&step["usd"], usd, &format!("step {index}'s dollars"));
        assert_eq!(
            step["unpriced_tokens"],
            json!(unpriced),
            "step {index}: {trend}"
        );
    }
    // The steps add up to the window.
    let window = store.cost_window(since, until).expect("window");
    let summed: f64 = steps.iter().map(|step| usd(&step["usd"])).sum();
    near(&window["total"]["usd"], summed, "the window's total");
    assert_eq!(window["total"]["unpriced_tokens"], json!(7325));

    // A window an exact number of steps long has no extra step.
    let exact = store
        .cost_trend(since, since + 2 * HOUR_MS, HOUR_MS)
        .expect("trend");
    assert_eq!(exact.as_array().map(Vec::len), Some(2), "{exact}");
    // An empty window, or a step under a millisecond, is no step.
    assert_eq!(
        store.cost_trend(since, since, HOUR_MS).expect("trend"),
        json!([])
    );
    assert_eq!(store.cost_trend(since, until, 0).expect("trend"), json!([]));
}

fn session_message(id: &str, model: &str, at_ms: i64, counts: [i64; 4]) -> SessionMessage {
    let [input, output, cache_write, cache_read] = counts;
    SessionMessage {
        project: "-data-tmp-ccd-rev-x".to_string(),
        session_id: "s1".to_string(),
        message_id: id.to_string(),
        model: model.to_string(),
        at_ms,
        input,
        output,
        cache_write,
        cache_read,
    }
}

#[test]
fn the_sessions_count_apart_from_the_engines_and_never_twice() {
    let (store, schema) = store("cost_sessions");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    // An engine's message, in the engines' record.
    usage(
        &store,
        &worker,
        1,
        ("msg_engine", "model-x", now),
        [100_000, 0, 0, 0],
    );
    store.cost_record(&prices(3.0)).expect("record");
    let engines = || store.cost_window(now - DAY_MS, now + 1000).expect("window");
    let before = engines();

    let mark = |offset: i64| SessionFile {
        file: "-data-tmp-ccd-rev-x/s1.jsonl".to_string(),
        inode: 42,
        offset_bytes: offset,
        length: offset,
        modified_ms: 7,
    };
    let first = [
        // $3 a million input: $0.30.
        session_message("msg_s1", "model-x", now, [100_000, 0, 0, 0]),
        // A model with no price: its tokens, no cost.
        session_message("msg_s2", "model-z", now + 1, [500, 50, 0, 0]),
        // The engine's message, also in this session's file: left to it.
        session_message("msg_engine", "model-x", now, [100_000, 0, 0, 0]),
    ];
    let done = store
        .cost_session_record(&prices(3.0), &first, &[mark(100)])
        .expect("record");
    assert_eq!((done.counted, done.changed, done.engine), (2, 0, 1));
    // Read again: nothing changes.
    let again = store
        .cost_session_record(&prices(3.0), &first[..2], &[mark(100)])
        .expect("record");
    assert_eq!((again.counted, again.changed, again.engine), (0, 0, 0));
    // A later line of msg_s1 whose usage grew: the larger usage, the
    // earlier time, repriced.
    let grown = store
        .cost_session_record(
            &prices(6.0),
            &[session_message(
                "msg_s1",
                "model-x",
                now + 5,
                [200_000, 0, 0, 0],
            )],
            &[mark(250)],
        )
        .expect("record");
    assert_eq!((grown.counted, grown.changed), (0, 1));
    assert_eq!(store.cost_session_files().expect("marks"), vec![mark(250)]);

    let sessions = store
        .cost_sessions(now - DAY_MS, now + 1000)
        .expect("sessions");
    near(
        &sessions["total"]["usd"],
        1.2,
        "msg_s1 at $6 a million, 200,000 tokens",
    );
    assert_eq!(sessions["total"]["unpriced_tokens"], 550);
    assert_eq!(sessions["rows"][0]["project"], "-data-tmp-ccd-rev-x");
    assert_eq!(sessions["counted_since_ms"], now);
    // A window ending at msg_s1's time leaves it out (the end is open).
    let edge = store.cost_sessions(now - DAY_MS, now).expect("sessions");
    assert_eq!(edge["rows"], json!([]), "{edge}");
    // A window before them holds none.
    let earlier = store
        .cost_sessions(now - DAY_MS, now - 1)
        .expect("sessions");
    assert_eq!(earlier["rows"], json!([]));
    near(&earlier["total"]["usd"], 0.0, "nothing before");
    // The engines' figures are as they were.
    assert_eq!(engines()["total"], before["total"]);
    assert_eq!(engines()["missions"], before["missions"]);

    let mut reader = common::as_login(&schema, "spawn_reader");
    let refused = reader
        .query_one(
            "select spawn_cost_session_record('{}'::jsonb, '[]'::jsonb, '[]'::jsonb)",
            &[],
        )
        .expect_err("the reader may not record");
    assert!(
        refused.code() == Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
        "{refused}"
    );
    // The reader reads the sessions' part, as /api/cost does.
    let rows = reader
        .query_one("select count(*) from spawn_cost_session_messages", &[])
        .expect("the reader reads")
        .get::<_, i64>(0);
    assert_eq!(rows, 2);
}

fn project_message(
    project: &str,
    id: &str,
    model: &str,
    at_ms: i64,
    counts: [i64; 4],
) -> SessionMessage {
    SessionMessage {
        project: project.to_string(),
        ..session_message(id, model, at_ms, counts)
    }
}

/// One session message as stored, read as the reader reads it:
/// `(model, at_ms, input_tokens, usd, rates)`.
fn held_message(schema: &str, id: &str) -> (String, i64, i64, f64, Value) {
    let (model, at_ms, counts, usd, rates) = held_counts(schema, id);
    (model, at_ms, counts[0], usd, rates)
}

/// [`held_message`] with all four counts: `(model, at_ms, [input, output,
/// cache_write, cache_read], usd, rates)`.
fn held_counts(schema: &str, id: &str) -> (String, i64, [i64; 4], f64, Value) {
    let mut reader = common::as_login(schema, "spawn_reader");
    let row = reader
        .query_one(
            "select model, at_ms, input_tokens, output_tokens, cache_write_tokens,
                    cache_read_tokens, usd::float8, rates
               from spawn_cost_session_messages where message_id = $1",
            &[&id],
        )
        .expect("the message is held");
    (
        row.get(0),
        row.get(1),
        [row.get(2), row.get(3), row.get(4), row.get(5)],
        row.get(6),
        row.get(7),
    )
}

/// Cost coverage 1a R2 (rev-b F1): the sessions' answer whole. Each project
/// is a row with its own dollars, tokens by kind and unpriced tokens, most
/// costly first. The total sums every kind. The window's start is closed
/// and its end open. `counted_since_ms` is the earliest message the record
/// holds, whatever the window.
#[test]
fn the_sessions_answer_names_each_project_whole() {
    let (store, _schema) = store("cost_sessions_rows");
    let now = store.database_now_ms().expect("now");
    let reviewer = "-data-tmp-ccd-rev-x";
    let owner = "-home-ckl-projects-Spawn";
    let messages = [
        // $3, $15, $3.75 and $0.30 a million: 0.3 + 0.03 + 0.01125 + 0.012.
        project_message(
            reviewer,
            "msg_r1",
            "model-x",
            now,
            [100_000, 2_000, 3_000, 40_000],
        ),
        // No price: 560 tokens, no dollars.
        project_message(reviewer, "msg_r2", "model-z", now + 1, [500, 50, 7, 3]),
        // The costlier project: $1.20.
        project_message(owner, "msg_o1", "model-x", now + 2, [400_000, 0, 0, 0]),
    ];
    let done = store
        .cost_session_record(&prices(3.0), &messages, &[])
        .expect("record");
    assert_eq!((done.counted, done.invalid), (3, 0));

    // A window starting exactly at msg_r1's time holds it.
    let answer = store.cost_sessions(now, now + 1000).expect("sessions");
    let rows = answer["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 2, "{answer}");
    assert_eq!(rows[0]["project"], owner, "most costly first: {answer}");
    near(&rows[0]["usd"], 1.2, "the owner's project");
    assert_eq!(
        rows[0]["tokens"],
        json!({"input": 400_000, "output": 0, "cache_write": 0, "cache_read": 0})
    );
    assert_eq!(rows[0]["unpriced_tokens"], 0);
    assert_eq!(rows[1]["project"], reviewer);
    near(&rows[1]["usd"], 0.353_25, "the reviewer's project");
    assert_eq!(
        rows[1]["tokens"],
        json!({"input": 100_500, "output": 2_050, "cache_write": 3_007, "cache_read": 40_003})
    );
    assert_eq!(rows[1]["unpriced_tokens"], 560);
    near(&answer["total"]["usd"], 1.553_25, "the total");
    assert_eq!(
        answer["total"]["tokens"],
        json!({"input": 500_500, "output": 2_050, "cache_write": 3_007, "cache_read": 40_003})
    );
    assert_eq!(answer["total"]["unpriced_tokens"], 560);
    assert_eq!(answer["counted_since_ms"], now);

    // A window starting after the reviewer's messages: the owner's alone,
    // and the record still counts since msg_r1.
    let later = store.cost_sessions(now + 2, now + 1000).expect("sessions");
    assert_eq!(later["rows"].as_array().map(Vec::len), Some(1), "{later}");
    assert_eq!(later["rows"][0]["project"], owner);
    assert_eq!(later["counted_since_ms"], now);
    // A window before every message: no rows, and the same since.
    let before = store.cost_sessions(now - DAY_MS, now).expect("sessions");
    assert_eq!(before["rows"], json!([]));
    assert_eq!(before["counted_since_ms"], now);
}

/// Cost coverage 1a R2 (rev-b F2, rev-h F2-F3): 041's fold. One call's lines
/// of a message give its largest usage at its earliest line's time and
/// model. A held message never shrinks. A larger usage is priced under the
/// held model at the call's prices, and its rates say so. An earlier time
/// moves the time alone. A line missing its model is not counted, and a
/// re-marked file takes its new inode.
#[test]
fn a_sessions_message_folds_by_its_largest_usage_and_earliest_line() {
    let (store, schema) = store("cost_sessions_fold");
    let now = store.database_now_ms().expect("now");
    let priced = |input: f64| {
        json!({
            "model-x": {"input": input, "output": 15, "cache_write": 3.75, "cache_read": 0.3},
            "model-y": {"input": 30.0, "output": 15, "cache_write": 3.75, "cache_read": 0.3},
        })
    };
    let line = |model: &str, at_ms: i64, input: i64| {
        session_message("msg_f", model, at_ms, [input, 0, 0, 0])
    };

    // One call, two lines of one message, the smaller first: the larger
    // usage, the earlier line's time and model.
    let first = store
        .cost_session_record(
            &priced(3.0),
            &[
                line("model-x", now, 100_000),
                line("model-y", now + 5, 200_000),
            ],
            &[],
        )
        .expect("record");
    assert_eq!((first.counted, first.changed), (1, 0));
    let (model, at_ms, input, usd, rates) = held_message(&schema, "msg_f");
    assert_eq!((model.as_str(), at_ms, input), ("model-x", now, 200_000));
    assert!((usd - 0.6).abs() < 1e-9, "200,000 at model-x's $3: {usd}");
    assert_eq!(rates, priced(3.0)["model-x"]);

    // A smaller usage read again (an earlier line after a mark reset): kept.
    let smaller = store
        .cost_session_record(&priced(3.0), &[line("model-x", now + 10, 50_000)], &[])
        .expect("record");
    assert_eq!((smaller.counted, smaller.changed), (0, 0));
    assert_eq!(held_message(&schema, "msg_f").2, 200_000, "never shrinks");

    // A larger usage on a line of another model, at new prices: the held
    // model's new price, and the rates it was priced with.
    let grown = store
        .cost_session_record(&priced(6.0), &[line("model-y", now + 20, 300_000)], &[])
        .expect("record");
    assert_eq!((grown.counted, grown.changed), (0, 1));
    let (model, at_ms, input, usd, rates) = held_message(&schema, "msg_f");
    assert_eq!((model.as_str(), at_ms, input), ("model-x", now, 300_000));
    assert!((usd - 1.8).abs() < 1e-9, "300,000 at model-x's $6: {usd}");
    assert_eq!(rates, priced(6.0)["model-x"]);

    // An earlier line with a smaller usage, every count of it non-zero (a
    // streamed message's earlier line, read again after a mark reset): the
    // time moves; the held counts, dollars and rates stay (rev-b R2 F1).
    let earlier = store
        .cost_session_record(
            &priced(3.0),
            &[session_message(
                "msg_f",
                "model-x",
                now - 5,
                [50_000, 7, 8, 9],
            )],
            &[],
        )
        .expect("record");
    assert_eq!((earlier.counted, earlier.changed), (0, 1));
    let (_, at_ms, counts, usd, rates) = held_counts(&schema, "msg_f");
    assert_eq!((at_ms, counts), (now - 5, [300_000, 0, 0, 0]));
    assert!((usd - 1.8).abs() < 1e-9, "not repriced: {usd}");
    assert_eq!(rates, priced(6.0)["model-x"]);

    // A line with no model is not counted, and says so.
    let invalid = store
        .cost_session_record(
            &priced(3.0),
            &[session_message("msg_g", "", now, [1, 0, 0, 0])],
            &[],
        )
        .expect("record");
    assert_eq!(
        (invalid.counted, invalid.changed, invalid.invalid),
        (0, 0, 1)
    );

    // A file replaced (a new inode) and read from 0 again: its mark is the new one.
    let mark = |inode: i64, offset: i64| SessionFile {
        file: "-data-tmp-ccd-rev-x/s1.jsonl".to_string(),
        inode,
        offset_bytes: offset,
        length: offset,
        modified_ms: 7,
    };
    store
        .cost_session_record(&priced(3.0), &[], &[mark(42, 100)])
        .expect("mark");
    store
        .cost_session_record(&priced(3.0), &[], &[mark(43, 10)])
        .expect("re-mark");
    assert_eq!(
        store.cost_session_files().expect("marks"),
        vec![mark(43, 10)]
    );
}

/// Cost coverage 1a R2 (rev-h F1): a message the sessions counted first,
/// because their pass read an engine's transcript before the engine's fold,
/// is the engines' once their record takes it, from the live usage or the
/// archive. It is never counted on both sides. A copy left by a race is
/// removed the next time the sessions read that message.
#[test]
fn an_engine_fold_takes_a_message_the_sessions_counted_first() {
    let (store, schema) = store("cost_sessions_engine_after");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    let sessions_usd = || {
        store
            .cost_sessions(now - DAY_MS, now + 1000)
            .expect("sessions")["total"]["usd"]
            .clone()
    };

    // The sessions read it first.
    let first = store
        .cost_session_record(
            &prices(3.0),
            &[session_message(
                "msg_live",
                "model-x",
                now,
                [100_000, 0, 0, 0],
            )],
            &[],
        )
        .expect("record");
    assert_eq!(first.counted, 1);
    near(&sessions_usd(), 0.3, "counted by the sessions first");
    // Then the engine's usage event is folded: the engines' alone.
    usage(
        &store,
        &worker,
        1,
        ("msg_live", "model-x", now),
        [100_000, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 1);
    near(&sessions_usd(), 0.0, "no longer the sessions'");
    near(
        &store.cost_window(now - DAY_MS, now + 1000).expect("window")["total"]["usd"],
        0.3,
        "the engines' once",
    );

    // The same through the archive's count.
    store
        .cost_session_record(
            &prices(3.0),
            &[session_message(
                "msg_old",
                "model-x",
                now + 1,
                [200_000, 0, 0, 0],
            )],
            &[],
        )
        .expect("record");
    near(&sessions_usd(), 0.6, "counted by the sessions first");
    let archived_now = store
        .cost_archive_record(
            &prices(3.0),
            &[archived(
                &worker.agent,
                "msg_old",
                "model-x",
                now + 1,
                200_000,
            )],
        )
        .expect("archive");
    assert_eq!(archived_now.counted, 1);
    near(&sessions_usd(), 0.0, "the archive took it");

    // A copy a race left (written here past the functions): the next read
    // of that message leaves it to the engines.
    let mut owner = common::admin(&schema);
    owner
        .execute(
            "insert into spawn_cost_session_messages
                 (message_id, project, session_id, model, at_ms, input_tokens, output_tokens,
                  cache_write_tokens, cache_read_tokens, usd, rates, recorded_at_ms)
             values ('msg_live', 'p', 's', 'model-x', $1, 100000, 0, 0, 0, 0.3, null, $1)",
            &[&now],
        )
        .expect("a raced copy");
    near(&sessions_usd(), 0.3, "the raced copy");
    let again = store
        .cost_session_record(
            &prices(3.0),
            &[session_message(
                "msg_live",
                "model-x",
                now,
                [100_000, 0, 0, 0],
            )],
            &[],
        )
        .expect("record");
    assert_eq!((again.counted, again.engine), (0, 1));
    near(&sessions_usd(), 0.0, "the raced copy is gone");
}

/// The sessions' record of `id` on a connection of its own, on a thread:
/// its backend's pid at once, then its answer.
fn sessions_record_aside(
    schema: &str,
    id: &str,
    at_ms: i64,
    input: i64,
) -> (
    i32,
    std::sync::mpsc::Receiver<Result<Value, String>>,
    std::thread::JoinHandle<()>,
) {
    let mut client = admin(schema);
    let pid: i32 = client
        .query_one("select pg_backend_pid()", &[])
        .expect("pid")
        .get(0);
    let messages = serde_json::to_value([session_message(id, "model-x", at_ms, [input, 0, 0, 0])])
        .expect("messages");
    let (sent, answer) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let done = client
            .query_one(
                "select spawn_cost_session_record($1, $2, '[]'::jsonb)",
                &[&prices(3.0), &messages],
            )
            .map(|row| row.get::<_, Value>(0))
            .map_err(|error| error.to_string());
        let _ = sent.send(done);
    });
    (pid, answer, thread)
}

/// Whether backend `pid` waits for the cost record's lock.
fn waits_for_the_cost_lock(watch: &mut postgres::Client, pid: i32) -> bool {
    for _ in 0..100 {
        let waiting: i64 = watch
            .query_one(
                "select count(*) from pg_locks
                  where locktype = 'advisory' and not granted and pid = $1
                    and classid = 0 and objid = 1399957341 and objsubid = 1",
                &[&pid],
            )
            .expect("locks")
            .get(0);
        if waiting == 1 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// Cost coverage 1b (rev-h n1): the engine folds and the sessions' record
/// take the cost record's lock, so they commit one after another. A
/// sessions' read of a message an engine fold has taken but not committed
/// waits for that commit, then leaves the message to the engines; it never
/// holds a copy beside theirs. Through the live fold and the archive's.
#[test]
fn the_sessions_record_waits_for_an_open_engine_fold_and_then_yields() {
    let (store, schema) = store("cost_sessions_lock");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_live", "model-x", now),
        [100_000, 0, 0, 0],
    );
    let mut watch = admin(&schema);
    let held = |watch: &mut postgres::Client| -> i64 {
        watch
            .query_one("select count(*) from spawn_cost_session_messages", &[])
            .expect("held")
            .get(0)
    };
    let wait = std::time::Duration::from_secs(2);

    // The live fold, open.
    let mut fold = admin(&schema);
    let mut open = fold.transaction().expect("begin");
    let folded: i32 = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect("fold")
        .get(0);
    assert_eq!(folded, 1);
    let (pid, answer, thread) = sessions_record_aside(&schema, "msg_live", now, 100_000);
    assert!(
        waits_for_the_cost_lock(&mut watch, pid),
        "the sessions' record waits for the lock"
    );
    assert!(answer.recv_timeout(wait).is_err(), "no answer while open");
    open.commit().expect("commit");
    let done = answer
        .recv_timeout(wait * 5)
        .expect("answered")
        .expect("record");
    thread.join().expect("thread");
    assert_eq!(
        (&done["counted"], &done["engine"]),
        (&json!(0), &json!(1)),
        "{done}"
    );
    assert_eq!(held(&mut watch), 0, "no sessions' copy");

    // The archive's fold, open.
    let messages = serde_json::to_value([archived(
        &worker.agent,
        "msg_old",
        "model-x",
        now + 1,
        200_000,
    )])
    .expect("messages");
    let mut open = fold.transaction().expect("begin");
    let archived_now: Value = open
        .query_one(
            "select spawn_cost_archive_record($1, $2)",
            &[&prices(3.0), &messages],
        )
        .expect("archive")
        .get(0);
    assert_eq!(archived_now["counted"], json!(1), "{archived_now}");
    let (pid, answer, thread) = sessions_record_aside(&schema, "msg_old", now + 1, 200_000);
    assert!(
        waits_for_the_cost_lock(&mut watch, pid),
        "the sessions' record waits for the lock"
    );
    assert!(answer.recv_timeout(wait).is_err(), "no answer while open");
    open.commit().expect("commit");
    let done = answer
        .recv_timeout(wait * 5)
        .expect("answered")
        .expect("record");
    thread.join().expect("thread");
    assert_eq!(
        (&done["counted"], &done["engine"]),
        (&json!(0), &json!(1)),
        "{done}"
    );
    assert_eq!(held(&mut watch), 0, "no sessions' copy");
}

/// The archive's count reads what the store knows of all its agents in one
/// call: their marks, and which have an execution.
#[test]
fn the_archives_agents_marks_and_executions_are_read_at_once() {
    let (store, _schema) = store("cost_archive_state");
    let (_mission, _task, worker) = one_task(&store);
    started(&store, &worker, 1);
    let file = |name: &str, length: i64| ArchiveFile {
        file: name.to_string(),
        length,
        modified_ms: 7,
    };
    store
        .cost_archive_mark(&worker.agent, &[file("b.jsonl", 2), file("a.jsonl", 1)])
        .expect("mark");
    store
        .cost_archive_mark("agent_nobody_9", &[file("n.jsonl", 3)])
        .expect("mark");
    store
        .cost_archive_mark("agent_not_asked_7", &[file("x.jsonl", 4)])
        .expect("mark");
    assert_eq!(
        store.cost_archive_state(&[]).expect("state"),
        ArchiveState::default()
    );
    let asked = [
        worker.agent.clone(),
        "agent_nobody_9".to_string(),
        "agent_none_8".to_string(),
    ];
    let state = store.cost_archive_state(&asked).expect("state");
    assert_eq!(
        state.marks,
        [
            (
                worker.agent.clone(),
                vec![file("a.jsonl", 1), file("b.jsonl", 2)]
            ),
            ("agent_nobody_9".to_string(), vec![file("n.jsonl", 3)]),
        ]
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>(),
        "the asked agents' marks alone, each by file"
    );
    assert_eq!(
        state.executed,
        std::iter::once(worker.agent.clone()).collect::<std::collections::BTreeSet<_>>(),
        "only an agent with an execution.started record"
    );
}

/// `sql` with its JSON `params` on a connection of its own, on a thread:
/// its answer, or none while it waits.
fn called_aside(
    schema: &str,
    sql: &'static str,
    params: (Value, Value),
) -> (
    std::sync::mpsc::Receiver<Result<Value, String>>,
    std::thread::JoinHandle<()>,
) {
    let mut client = admin(schema);
    let (sent, answer) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let done = client
            .query_one(sql, &[&params.0, &params.1])
            .map(|row| row.get::<_, Value>(0))
            .map_err(|error| error.to_string());
        let _ = sent.send(done);
    });
    (answer, thread)
}

/// A call that has nothing to write to the cost record takes no lock: the
/// archive's messages of an agent with no execution, and a sessions' call
/// with nothing in it, answer while another connection holds the lock. One
/// with a message to place, and a sessions' file mark alone (it takes the
/// lock before a file's row, as every sessions' call does), wait for it.
#[test]
fn a_call_with_nothing_to_record_never_waits_for_the_cost_lock() {
    let (store, schema) = store("cost_lock_free");
    let (_mission, _task, worker) = one_task(&store);
    started(&store, &worker, 1);
    let now = store.database_now_ms().expect("now");
    let mut holder = admin(&schema);
    let mut held = holder.transaction().expect("begin");
    held.execute("select pg_advisory_xact_lock(1399957341)", &[])
        .expect("hold the cost record's lock");
    let wait = std::time::Duration::from_secs(5);

    let nobody = serde_json::to_value([
        archived("agent_nobody_9", "msg_a", "model-x", now, 5),
        archived("agent_nobody_9", "msg_b", "model-x", now, 6),
    ])
    .expect("messages");
    let (answer, thread) = called_aside(
        &schema,
        "select spawn_cost_archive_record($1, $2)",
        (prices(3.0), nobody),
    );
    let done = answer
        .recv_timeout(wait)
        .expect("answered while the lock is held")
        .expect("archive");
    thread.join().expect("thread");
    assert_eq!(done, json!({"counted": 0, "unplaced": 2}));

    let mark = serde_json::to_value([SessionFile {
        file: "p/s.jsonl".to_string(),
        inode: 1,
        offset_bytes: 10,
        length: 10,
        modified_ms: 1,
    }])
    .expect("files");
    let (answer, thread) = called_aside(
        &schema,
        "select spawn_cost_session_record($1, '[]'::jsonb, $2)",
        (json!({}), json!([])),
    );
    let done = answer
        .recv_timeout(wait)
        .expect("answered while the lock is held")
        .expect("nothing");
    thread.join().expect("thread");
    assert_eq!(done["counted"], json!(0), "{done}");
    let (marked, marking) = called_aside(
        &schema,
        "select spawn_cost_session_record($1, '[]'::jsonb, $2)",
        (json!({}), mark),
    );

    // A message to place: it waits for the lock, then counts.
    let placed = serde_json::to_value([archived(&worker.agent, "msg_c", "model-x", now, 7)])
        .expect("messages");
    let (answer, thread) = called_aside(
        &schema,
        "select spawn_cost_archive_record($1, $2)",
        (prices(3.0), placed),
    );
    assert!(
        answer
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_err(),
        "no answer while the lock is held"
    );
    assert!(
        marked.try_recv().is_err(),
        "the mark alone waits for the lock too"
    );
    held.commit().expect("release");
    let done = answer
        .recv_timeout(wait)
        .expect("answered")
        .expect("archive");
    thread.join().expect("thread");
    assert_eq!(done, json!({"counted": 1, "unplaced": 0}));
    let done = marked.recv_timeout(wait).expect("answered").expect("mark");
    marking.join().expect("thread");
    assert_eq!(done["counted"], json!(0), "{done}");
    assert_eq!(
        store
            .cost_session_files()
            .expect("marks")
            .into_iter()
            .map(|mark| mark.file)
            .collect::<Vec<_>>(),
        vec!["p/s.jsonl".to_string()],
        "the mark alone was written"
    );
}

/// A `message.received` event (one the log decodes) appended to `session`
/// on `client`: its id.
fn appended(client: &mut impl postgres::GenericClient, session: &str) -> i64 {
    client
        .query_one(
            "select out_id from spawn_append_trusted(replace($1, 'session_', 'agent_'), $1,
                                                     null, 'bridge', null, $2)",
            &[
                &session,
                // A unit variant, as the store writes it: no `detail`.
                &serde_json::to_value(EventKind::MessageReceived).expect("the kind"),
            ],
        )
        .expect("append")
        .get(0)
}

/// Whether the global read after `after` returns event `id`, decoded.
fn read_has(store: &PostgresStore, after: i64, id: i64) -> bool {
    use spawn_core::event::GlobalPosition;
    store
        .read_global(
            GlobalPosition(u64::try_from(after).expect("position")),
            1_000,
        )
        .expect("read")
        .iter()
        .any(|record| {
            record.position.0 == u64::try_from(id).expect("id")
                && record.event.kind == EventKind::MessageReceived
        })
}

/// Whether the watermark reaches `id` within about 2 s: other schemas'
/// transactions (tests beside this one) may hold it a moment.
fn reaches(store: &PostgresStore, id: i64) -> bool {
    for _ in 0..100 {
        if store.watermark().expect("watermark") >= id {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// Review round 3 of #391: an open cost fold that wrote holds the commit
/// watermark back, fail-closed (an event committed after it began is not
/// read), and `watermark_status` says it is held; once it commits, the
/// watermark reaches that event and the global read decodes it.
#[test]
fn an_open_cost_fold_holds_the_watermark_until_it_commits() {
    let (store, schema) = store("cost_fold_watermark");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_held", "model-x", now),
        [100, 0, 0, 0],
    );
    let before = store.watermark().expect("watermark");

    let mut fold = admin(&schema);
    let mut open = fold.transaction().expect("begin");
    let folded: i32 = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect("fold")
        .get(0);
    assert_eq!(folded, 1, "the fold wrote, and holds its transaction open");

    let mut other = admin(&schema);
    let event = appended(&mut other, "session_after_fold");
    let status = store.watermark_status().expect("status");
    assert!(status.held, "our open fold holds it: {status:?}");
    assert_eq!(
        status.watermark, before,
        "fail-closed: nothing past the fold"
    );
    assert!(!read_has(&store, before, event), "not read while held");

    open.commit().expect("commit");
    assert!(reaches(&store, event), "the watermark reaches it");
    assert!(read_has(&store, before, event), "read once it committed");
}

/// An idle cost pass (no usage event in its window), an archive call of
/// agents with no execution and an empty sessions call write nothing: this
/// transaction takes no id.
#[test]
fn an_idle_cost_pass_takes_no_transaction_id() {
    let (store, schema) = store("cost_idle_pass");
    let now = store.database_now_ms().expect("now");
    let mut client = admin(&schema);
    let mut open = client.transaction().expect("begin");
    let folded: i32 = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect("fold")
        .get(0);
    assert_eq!(folded, 0);
    let nobody = serde_json::to_value([archived("agent_nobody_9", "msg_a", "model-x", now, 5)])
        .expect("messages");
    let archived_now: Value = open
        .query_one(
            "select spawn_cost_archive_record($1, $2)",
            &[&prices(3.0), &nobody],
        )
        .expect("archive")
        .get(0);
    assert_eq!(archived_now, json!({"counted": 0, "unplaced": 1}));
    let idle: Value = open
        .query_one(
            "select spawn_cost_session_record($1, '[]'::jsonb, '[]'::jsonb)",
            &[&prices(3.0)],
        )
        .expect("sessions")
        .get(0);
    assert_eq!(idle["counted"], json!(0));
    let xid: Option<String> = open
        .query_one("select pg_current_xact_id_if_assigned()::text", &[])
        .expect("xid")
        .get(0);
    assert_eq!(xid, None, "no transaction id was taken");
    open.commit().expect("commit");
}

/// Review round 4 of #391: a fold whose window holds only messages it has
/// folded as they are (none new, none larger, none earlier) writes nothing:
/// it takes no transaction id and does not wait for the cost record's lock.
#[test]
fn a_fold_with_nothing_changed_takes_no_lock_and_no_id() {
    let (store, schema) = store("cost_fold_unchanged");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_once", "model-x", now),
        [100, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("fold"), 1);

    let mut holder = admin(&schema);
    let mut held = holder.transaction().expect("begin");
    held.execute("select pg_advisory_xact_lock(1399957341)", &[])
        .expect("hold the cost record's lock");
    let mut client = admin(&schema);
    let mut open = client.transaction().expect("begin");
    // A wait for the lock would fail here, not hang.
    open.batch_execute("set local lock_timeout = '2s'")
        .expect("lock timeout");
    let again: i32 = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect("answered without the lock")
        .get(0);
    assert_eq!(again, 0, "nothing changed");
    let xid: Option<String> = open
        .query_one("select pg_current_xact_id_if_assigned()::text", &[])
        .expect("xid")
        .get(0);
    assert_eq!(xid, None, "no transaction id was taken");
    open.commit().expect("commit");

    // A larger usage of the same message is a change: it waits, then folds.
    usage(
        &store,
        &worker,
        1,
        ("msg_once", "model-x", now),
        [200, 0, 0, 0],
    );
    let mut open = client.transaction().expect("begin");
    open.batch_execute("set local lock_timeout = '500ms'")
        .expect("lock timeout");
    let waited = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect_err("a change waits for the lock");
    assert_eq!(
        waited.code(),
        Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE),
        "{waited}"
    );
    open.rollback().expect("rollback");
    held.commit().expect("release");
    assert_eq!(store.cost_record(&prices(3.0)).expect("fold"), 1);
}

/// Review rounds 5 and 6 of #391: the fold's pre-check makes the very
/// selection the fold makes. A message held at 100 tokens, then lines of it
/// at its time that are no usage (a count missing, a count that is not a
/// number, no model, a count below zero) change nothing: no error, no lock,
/// no transaction id. A larger line is a change both see: it waits for the
/// lock, then folds to it; then nothing again. A 19-digit count folds
/// exactly.
#[test]
#[allow(clippy::too_many_lines)]
fn the_folds_pre_check_and_its_fold_select_the_same_lines() {
    let (store, schema) = store("cost_fold_same_lines");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_same", "model-x", now),
        [100, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("fold"), 1);

    let mut writer = admin(&schema);
    let execution: String = writer
        .query_one(
            "select execution_id from spawn_events
              where session_id = $1 and event_name = 'execution.started'",
            &[&worker.session],
        )
        .expect("the execution")
        .get(0);
    let mut line = |key: &str, detail: Value| {
        writer
            .execute(
                "select spawn_append_trusted($1, $2, $3, 'claude', $4,
                                             jsonb_build_object('name', 'model.usage',
                                                                'detail', $5::jsonb))",
                &[&worker.agent, &worker.session, &execution, &key, &detail],
            )
            .expect("append");
    };
    // A count missing, with a larger input; a count that is not a number.
    line(
        "usage:missing",
        json!({"message_id": "msg_same", "model": "model-x", "at_ms": now,
               "input_tokens": 500, "cache_write_tokens": 0, "cache_read_tokens": 0}),
    );
    line(
        "usage:malformed",
        json!({"message_id": "msg_same", "model": "model-x", "at_ms": now,
               "input_tokens": "lots", "output_tokens": 0, "cache_write_tokens": 0,
               "cache_read_tokens": 0}),
    );
    // No model; a count below zero.
    line(
        "usage:no-model",
        json!({"message_id": "msg_same", "at_ms": now,
               "input_tokens": 900, "output_tokens": 0, "cache_write_tokens": 0,
               "cache_read_tokens": 0}),
    );
    line(
        "usage:negative",
        json!({"message_id": "msg_same", "model": "model-x", "at_ms": now,
               "input_tokens": 900, "output_tokens": -50, "cache_write_tokens": 0,
               "cache_read_tokens": 0}),
    );

    let mut holder = admin(&schema);
    let mut held = holder.transaction().expect("begin");
    held.execute("select pg_advisory_xact_lock(1399957341)", &[])
        .expect("hold the cost record's lock");
    let mut client = admin(&schema);
    let unchanged = |client: &mut postgres::Client| {
        let mut open = client.transaction().expect("begin");
        // A wait for the lock would fail here, not hang.
        open.batch_execute("set local lock_timeout = '2s'")
            .expect("lock timeout");
        let folded: i32 = open
            .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
            .expect("answered without the lock, and without an error")
            .get(0);
        let xid: Option<String> = open
            .query_one("select pg_current_xact_id_if_assigned()::text", &[])
            .expect("xid")
            .get(0);
        open.commit().expect("commit");
        (folded, xid)
    };
    assert_eq!(unchanged(&mut client), (0, None), "no usage in those lines");

    // A larger line at the same time: a change, for both.
    line(
        "usage:larger",
        json!({"message_id": "msg_same", "model": "model-x", "at_ms": now,
               "input_tokens": 200, "output_tokens": 0, "cache_write_tokens": 0,
               "cache_read_tokens": 0}),
    );
    let mut open = client.transaction().expect("begin");
    open.batch_execute("set local lock_timeout = '500ms'")
        .expect("lock timeout");
    let waited = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect_err("a change waits for the lock");
    assert_eq!(
        waited.code(),
        Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE),
        "{waited}"
    );
    open.rollback().expect("rollback");
    held.commit().expect("release");
    assert_eq!(store.cost_record(&prices(3.0)).expect("fold"), 1);
    let input: i64 = client
        .query_one(
            "select input_tokens from spawn_cost_messages where message_id = 'msg_same'",
            &[],
        )
        .expect("held")
        .get(0);
    assert_eq!(input, 200, "the larger line, never the one missing a count");
    assert_eq!(unchanged(&mut client), (0, None), "nothing changed again");

    // A 19-digit count is a count: it folds, exactly.
    usage(
        &store,
        &worker,
        1,
        ("msg_big", "model-x", now),
        [1_000_000_000_000_000_000, 0, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("fold"), 1);
    let big: i64 = client
        .query_one(
            "select input_tokens from spawn_cost_messages where message_id = 'msg_big'",
            &[],
        )
        .expect("held")
        .get(0);
    assert_eq!(big, 1_000_000_000_000_000_000);
    assert_eq!(
        unchanged(&mut client),
        (0, None),
        "and then nothing changed"
    );
}

/// Review round 7 of #391: a message whose four counts add past a bigint
/// (`[i64::MAX, 1, 0, 0]`, a model with no price) folds, and every read of
/// the record (the window, its summary, its trend, the token trend) sums
/// it without an overflow. A time at a bigint's ends counts; one past them
/// is no usage: skipped by the pre-check and the fold alike, with no error.
#[test]
#[allow(clippy::too_many_lines)]
fn counts_past_a_bigint_together_and_times_at_its_ends_read_cleanly() {
    let (store, schema) = store("cost_bigint_ends");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    let largest = u64::try_from(i64::MAX).expect("i64::MAX");
    usage(
        &store,
        &worker,
        1,
        ("msg_huge", "model-unpriced", now),
        [largest, 1, 0, 0],
    );
    assert_eq!(store.cost_record(&prices(3.0)).expect("fold"), 1);
    let combined = "9223372036854775808";
    let window = store
        .cost_window(now - DAY_MS, now + 1000)
        .expect("the window");
    assert!(window.to_string().contains(combined), "{window}");
    let summary = store
        .cost_summary(now - DAY_MS, now + 1000)
        .expect("the summary");
    assert!(summary.to_string().contains(combined), "{summary}");
    let trend = store
        .cost_trend(now - DAY_MS, now + 1000, 3_600_000)
        .expect("the trend");
    assert!(trend.to_string().contains(combined), "{trend}");
    let tokens = store
        .token_trend(now - DAY_MS, now + 1000, 3_600_000)
        .expect("the token trend");
    assert!(tokens.to_string().contains(combined), "{tokens}");

    // An unpriced session message past a bigint together: recorded, read
    // whole, and recorded again unchanged (its held total compared in
    // numeric, as is the new one's).
    let huge = [session_message(
        "msg_session_huge",
        "model-unpriced",
        now,
        [i64::MAX, 1, 0, 0],
    )];
    let first = store
        .cost_session_record(&prices(3.0), &huge, &[])
        .expect("the session record");
    assert_eq!(
        (first.counted, first.changed, first.invalid),
        (1, 0, 0),
        "recorded"
    );
    let sessions = store
        .cost_sessions(now - DAY_MS, now + 1000)
        .expect("the sessions");
    assert!(sessions.to_string().contains(combined), "{sessions}");
    let again = store
        .cost_session_record(&prices(3.0), &huge, &[])
        .expect("the same message again");
    assert_eq!(
        (again.counted, again.changed, again.invalid),
        (0, 0, 0),
        "the same message again changes nothing"
    );

    // Times at a bigint's ends, and one past each.
    let mut writer = admin(&schema);
    let execution: String = writer
        .query_one(
            "select execution_id from spawn_events
              where session_id = $1 and event_name = 'execution.started'",
            &[&worker.session],
        )
        .expect("the execution")
        .get(0);
    for (id, at) in [
        ("msg_min", "-9223372036854775808"),
        ("msg_max", "9223372036854775807"),
        ("msg_under", "-9223372036854775809"),
        ("msg_over", "9223372036854775808"),
    ] {
        // As text, so the number reaches the store exactly.
        let detail = format!(
            r#"{{"message_id": "{id}", "model": "model-x", "at_ms": {at},
                "input_tokens": 1, "output_tokens": 0, "cache_write_tokens": 0,
                "cache_read_tokens": 0}}"#
        );
        writer
            .execute(
                "select spawn_append_trusted($1, $2, $3, 'claude', $4,
                                             jsonb_build_object('name', 'model.usage',
                                                                'detail', $5::text::jsonb))",
                &[&worker.agent, &worker.session, &execution, &id, &detail],
            )
            .expect("append");
    }
    assert_eq!(
        store.cost_record(&prices(3.0)).expect("no error"),
        2,
        "the two at the ends, not the two past them"
    );
    let ends: Vec<(String, i64)> = writer
        .query(
            "select message_id, at_ms from spawn_cost_messages
              where message_id in ('msg_min', 'msg_max', 'msg_under', 'msg_over')
              order by message_id",
            &[],
        )
        .expect("held")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        ends,
        vec![
            ("msg_max".to_string(), i64::MAX),
            ("msg_min".to_string(), i64::MIN),
        ]
    );
    // Again: the two past the ends are still no change, before the lock.
    let mut open = writer.transaction().expect("begin");
    let again: i32 = open
        .query_one("select spawn_cost_record($1)", &[&prices(3.0)])
        .expect("no error")
        .get(0);
    let xid: Option<String> = open
        .query_one("select pg_current_xact_id_if_assigned()::text", &[])
        .expect("xid")
        .get(0);
    open.commit().expect("commit");
    assert_eq!((again, xid), (0, None));
}

/// P4: the board says what a task ran on beside its label: its latest
/// recorded call's model (`served_model`), and the engine and launch model
/// its session's start names; the supervisor's login, which reads neither
/// table, reads it too (`spawn_task_models`), and the per-task lookup is an
/// index scan.
#[test]
fn the_board_names_a_tasks_served_and_launch_models_for_every_login() {
    let (store, schema) = store("cost_served_model");
    let (mission, task, worker) = one_task(&store);
    let models = |store: &PostgresStore| {
        let mission = store
            .mission_by_id(mission)
            .expect("read")
            .expect("mission");
        let task = &mission["tasks"][0];
        (
            task["served_model"].clone(),
            task["launch_engine"].clone(),
            task["launch_model"].clone(),
        )
    };
    assert_eq!(models(&store), (Value::Null, Value::Null, Value::Null));
    append(
        &store,
        &worker,
        1,
        "start-1",
        EventKind::ExecutionStarted {
            engine: "agy".to_string(),
            workspace: WorkspaceId::new("1:/workspaces/1").expect("valid"),
            command_id: CommandId(1),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: Some(spawn_core::event::LaunchSummary {
                model: Some("gemini-pro".to_string()),
                ..Default::default()
            }),
        },
    );
    let now = store.database_now_ms().expect("now");
    usage(
        &store,
        &worker,
        1,
        ("msg_a", "gemini-flash", now),
        [1, 1, 0, 0],
    );
    usage(
        &store,
        &worker,
        1,
        ("msg_b", "gemini-3-pro", now + 5),
        [1, 1, 0, 0],
    );
    store.cost_record(&prices(3.0)).expect("the cost fold");
    let expected = (json!("gemini-3-pro"), json!("agy"), json!("gemini-pro"));
    assert_eq!(models(&store), expected);

    let url = spawn_postgres::role_url_with_passfile(
        &common::schema_url(&schema),
        "spawn_supervisor",
        None,
    )
    .expect("the login's URL");
    let supervisor =
        PostgresStore::connect_with_options(&url, &spawn_postgres::ConnectOptions::default())
            .expect("the supervisor connects");
    assert_eq!(models(&supervisor), expected, "the supervisor reads it");

    let mut client = admin(&schema);
    client
        .batch_execute("analyze spawn_cost_messages; set enable_seqscan = off")
        .expect("prefer an index");
    let plan: Value = client
        .query_one(
            "explain (format json) select c.model from spawn_cost_messages c
              where c.task_id = $1 order by c.at_ms desc limit 1",
            &[&task],
        )
        .expect("the plan")
        .get(0);
    assert!(
        plan.to_string().contains("spawn_cost_messages_task"),
        "the latest call per task is read through its index: {plan}"
    );
}

/// The price lookup strips an effort tier and a 6-8 digit date stamp, so a
/// fold prices a suffixed fleet name under its base key; a model no key
/// matches stays `usd`/`rates` null (never $0).
#[test]
fn cost_record_resolves_suffixed_models_and_leaves_unknown_unpriced() {
    let (store, schema) = store("cost_suffix_lookup");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    usage(
        &store,
        &worker,
        1,
        ("msg_effort", "gemini-4-neon-high", now),
        [1_000_000, 0, 0, 0],
    );
    usage(
        &store,
        &worker,
        1,
        ("msg_date", "deepseek-v4-1-flash-261017", now),
        [1_000_000, 0, 0, 0],
    );
    usage(
        &store,
        &worker,
        1,
        ("msg_zero", "model_api/seed-serving-dev-test-20261128", now),
        [10, 0, 0, 0],
    );
    usage(
        &store,
        &worker,
        1,
        ("msg_unknown", "fleet-mystery-9", now),
        [100, 0, 0, 0],
    );
    let prices = json!({
        "gemini-4-neon": {"input": 1.25, "output": 10.0, "cache_write": 1.25, "cache_read": 0.3125},
        "deepseek-v4-1-flash": {"input": 0.27, "output": 1.10, "cache_write": 0.27, "cache_read": 0.07},
        "model_api/seed-serving-dev-test": {"input": 0.0, "output": 0.0, "cache_write": 0.0, "cache_read": 0.0},
    });
    assert_eq!(store.cost_record(&prices).expect("record"), 4);

    let mut client = admin(&schema);
    let mut row = |id: &str| -> (Option<f64>, Option<f64>) {
        client
            .query_one(
                "select usd::float8, (rates->>'input')::float8
                   from spawn_cost_messages where message_id = $1",
                &[&id],
            )
            .map(|r| (r.get(0), r.get(1)))
            .expect("the folded row")
    };
    let (usd, rate_input) = row("msg_effort");
    assert!((usd.unwrap() - 1.25).abs() < 1e-9, "effort usd {usd:?}");
    assert!(
        (rate_input.unwrap() - 1.25).abs() < 1e-9,
        "effort rates {rate_input:?}"
    );
    let (usd, rate_input) = row("msg_date");
    assert!((usd.unwrap() - 0.27).abs() < 1e-9, "date usd {usd:?}");
    assert!(
        (rate_input.unwrap() - 0.27).abs() < 1e-9,
        "date rates {rate_input:?}"
    );
    let (usd, rate_input) = row("msg_zero");
    assert_eq!(usd, Some(0.0), "the explicit $0 seed price is priced");
    assert_eq!(rate_input, Some(0.0));
    let (usd, rates) = row("msg_unknown");
    assert_eq!(usd, None, "unknown stays unpriced");
    assert_eq!(rates, None);
}

fn cost_message_row(schema: &str, id: &str) -> (Option<f64>, Option<f64>, Option<String>) {
    let mut client = admin(schema);
    client
        .query_one(
            "select usd::float8, (rates->>'input')::float8, rates::text
               from spawn_cost_messages where message_id = $1",
            &[&id],
        )
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .expect("the message")
}

fn cost_session_row(schema: &str, id: &str) -> (Option<f64>, Option<f64>) {
    let mut client = admin(schema);
    client
        .query_one(
            "select usd::float8, (rates->>'input')::float8
               from spawn_cost_session_messages where message_id = $1",
            &[&id],
        )
        .map(|r| (r.get(0), r.get(1)))
        .expect("the session row")
}

/// The startup backfill fills only rows with both `usd` and `rates` null
/// that now resolve, in both cost records; it never rewrites a priced row
/// (even at new rates) or a row that already carries rates.
#[test]
fn backfill_unpriced_fills_only_both_null_rows_and_keeps_priced() {
    let (store, schema) = store("cost_backfill");
    let (_mission, _task, worker) = one_task(&store);
    let now = store.database_now_ms().expect("now");
    started(&store, &worker, 1);
    // Old prices know only model-x: every fleet name is unpriced.
    let lines: [(&str, &str, [u64; 4]); 5] = [
        ("msg_x", "model-x", [100_000, 0, 0, 0]),
        ("msg_effort", "gemini-4-neon-high", [1_000_000, 0, 0, 0]),
        (
            "msg_date",
            "deepseek-v4-1-flash-261017",
            [1_000_000, 0, 0, 0],
        ),
        ("msg_unknown", "mystery-model", [1000, 0, 0, 0]),
        ("msg_rates_only", "gemini-4-neon", [1000, 0, 0, 0]),
    ];
    for (id, model, counts) in lines {
        usage(&store, &worker, 1, (id, model, now), counts);
    }
    assert_eq!(store.cost_record(&prices(3.0)).expect("record"), 5);
    // A sessions' unpriced row and an already-priced one.
    let sessions = [
        session_message("ses_neon", "gemini-4-neon", now, [1_000_000, 0, 0, 0]),
        session_message("ses_x", "model-x", now, [100_000, 0, 0, 0]),
    ];
    assert_eq!(
        store
            .cost_session_record(&prices(3.0), &sessions, &[])
            .expect("sessions")
            .counted,
        2
    );
    // A row carrying rates but no usd is outside the both-null rule.
    let mut admin = admin(&schema);
    admin
        .execute(
            "update spawn_cost_messages set rates = '{}'::jsonb where message_id = 'msg_rates_only'",
            &[],
        )
        .expect("mark rates-only");

    // New prices add the fleet bases and a much higher model-x rate.
    let new_prices = json!({
        "model-x": {"input": 999.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.3},
        "gemini-4-neon": {"input": 1.25, "output": 10.0, "cache_write": 1.25, "cache_read": 0.3125},
        "deepseek-v4-1-flash": {"input": 0.27, "output": 1.10, "cache_write": 0.27, "cache_read": 0.07},
    });
    // Two engine rows (effort, date) plus one sessions' row.
    assert_eq!(
        store.cost_backfill_unpriced(&new_prices).expect("backfill"),
        3
    );
    assert_eq!(store.cost_backfill_unpriced(&new_prices).expect("again"), 0);

    let (usd, rate_input, _) = cost_message_row(&schema, "msg_effort");
    assert!((usd.unwrap() - 1.25).abs() < 1e-9);
    assert!((rate_input.unwrap() - 1.25).abs() < 1e-9);
    let (usd, rate_input, _) = cost_message_row(&schema, "msg_date");
    assert!((usd.unwrap() - 0.27).abs() < 1e-9);
    assert!((rate_input.unwrap() - 0.27).abs() < 1e-9);
    let (usd, rates, _) = cost_message_row(&schema, "msg_unknown");
    assert_eq!((usd, rates), (None, None));
    let (usd, _, rates_text) = cost_message_row(&schema, "msg_rates_only");
    assert_eq!(usd, None, "still no usd");
    assert_eq!(rates_text.as_deref(), Some("{}"), "rates untouched");
    // The already-priced model-x row keeps its original $3 rates and $0.30.
    let (usd, rate_input, _) = cost_message_row(&schema, "msg_x");
    assert!((usd.unwrap() - 0.3).abs() < 1e-9, "{usd:?}");
    assert!((rate_input.unwrap() - 3.0).abs() < 1e-9, "old rate kept");

    let (usd, rate_input) = cost_session_row(&schema, "ses_neon");
    assert!((usd.unwrap() - 1.25).abs() < 1e-9);
    assert!((rate_input.unwrap() - 1.25).abs() < 1e-9);
    let (usd, rate_input) = cost_session_row(&schema, "ses_x");
    assert!((usd.unwrap() - 0.3).abs() < 1e-9);
    assert!(
        (rate_input.unwrap() - 3.0).abs() < 1e-9,
        "priced session untouched"
    );
}

#[test]
fn backfill_unpriced_is_owner_only() {
    let (_store, schema) = store("cost_backfill_owner");
    let mut reader = common::as_login(&schema, "spawn_reader");
    let refused = reader
        .query_one("select spawn_cost_backfill_unpriced('{}'::jsonb)", &[])
        .expect_err("the reader may not backfill");
    assert_eq!(
        refused.code(),
        Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
        "{refused}"
    );
}

#[test]
fn price_registration_is_atomic_and_visible_to_an_existing_writer() {
    use spawn_postgres::ModelPrice::{Like, Lookup, Rates};
    let (store, schema) = store("cost_register");
    let now = store.database_now_ms().unwrap();
    let empty = json!({});
    let model = "new-high-20261201";
    let preset = json!({"type":"preset.registered","preset_id":"first","engine_label":"claude",
        "model_label":model,"model_profile":"default","cost_rank":1});
    let write = |id| {
        store
            .cost_session_record(
                &empty,
                &[session_message(id, model, now, [1_000_000, 0, 0, 0])],
                &[],
            )
            .unwrap()
    };
    write("before");
    assert!(
        store
            .cost_price(&empty, model, &Lookup {}, Some(&preset))
            .is_err()
    );
    store.cost_seed(&prices(3.0), &prices(4.0)).unwrap();
    let (_, count) = store
        .cost_price(&empty, "new", &Like("model-x".into()), None)
        .unwrap();
    assert_eq!(count, 1);
    assert!(
        store
            .cost_price(&empty, model, &Lookup {}, Some(&preset))
            .unwrap()
            .0
            .is_some()
    );
    assert!(
        store
            .cost_price(&empty, model, &Rates([0.0; 4]), Some(&preset))
            .is_err()
    );
    write("after");
    store
        .cost_price(&empty, "new", &Rates([0.0; 4]), None)
        .unwrap();
    store.cost_seed(&prices(3.0), &prices(3.0)).unwrap();
    write("free");
    for (id, expected) in [("before", 4.0), ("after", 4.0), ("free", 0.0)] {
        assert_eq!(cost_session_row(&schema, id).0, Some(expected));
    }
}

// --- Per-execution usage coverage (GitHub #728) -------------------------
//
// The denominator is the remote agent jobs that finished in the window, and
// each is joined by execution id (`exec_<job_id>`) to the very cost record
// `/api/cost` totals. These cases replay the desensitised 17 = 2 + 15
// sample, prove the fold and the coverage read are idempotent, and show a
// late usage line moving only its own execution's coverage.

/// A node whose last beat names its daemon version; every fixture job runs
/// on it unless a case says otherwise.
fn coverage_node(db: &mut postgres::Client, name: &str, version: &str) {
    db.execute(
        "insert into spawn_node_state (name, node_id, pubkey, status, beat)
         values ($1, repeat('a', 64), decode(repeat('ab', 32), 'hex'), 'active',
                 jsonb_build_object('node_version', $2::text))",
        &[&name, &version],
    )
    .expect("a node");
}

/// One remote agent job that finished at `finished`, with the model its
/// grant requested (`""` when it pinned none).
fn coverage_job(
    db: &mut postgres::Client,
    job: &str,
    state: &str,
    exit_code: Option<i32>,
    attempts: i32,
    requested_model: &str,
    finished: i64,
) {
    let spec = if requested_model.is_empty() {
        json!({"inputs": {"engine": "claude"}})
    } else {
        json!({"inputs": {"engine": "claude", "model": requested_model}})
    };
    db.execute(
        "insert into spawn_remote_jobs
             (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms,
              finished_at_ms, exit_code, attempts, node_id)
         values ($1, 'agent', $2, 1, 42, $3, $4, $5, $6, $7, repeat('a', 64))",
        &[
            &job,
            &state,
            &spec,
            &(finished - 3_600_000),
            &finished,
            &exit_code,
            &attempts,
        ],
    )
    .expect("a job");
}

/// One `agent.observed` entry of `execution` with the fidelity the node's
/// fusion reached (the evidence a missing usage is judged by).
fn coverage_observe(db: &mut postgres::Client, execution: &str, fidelity: &str, key: &str) {
    let kind = json!({"name": "agent.observed", "detail": {
        "terminal_address": "n252/term", "engine": "claude", "fidelity": fidelity,
        "event_kind": "assistant_message"
    }});
    db.query(
        "select * from spawn_append_trusted(
             'agent_term_cov', 'session_term_cov', $1, 'observer', $2, $3)",
        &[&execution, &key, &kind],
    )
    .expect("an observation");
}

/// One `model.usage` line, as a node's push records it, that the cost fold
/// reads into `spawn_cost_messages`.
fn coverage_usage(
    db: &mut postgres::Client,
    execution: &str,
    message: &str,
    model: &str,
    at_ms: i64,
    input: i64,
    key: &str,
) {
    let kind = json!({"name": "model.usage", "detail": {
        "message_id": message, "model": model, "at_ms": at_ms,
        "input_tokens": input, "output_tokens": 0,
        "cache_write_tokens": 0, "cache_read_tokens": 0
    }});
    db.query(
        "select * from spawn_append_trusted(
             'agent_term_cov', 'session_term_cov', $1, 'usage', $2, $3)",
        &[&execution, &key, &kind],
    )
    .expect("a usage line");
}

/// The cost record's rows: message id, the execution that first held it,
/// and its dollars in µUSD (null when unpriced).
fn coverage_messages(db: &mut postgres::Client) -> Vec<(String, String, Option<i64>)> {
    db.query(
        "select message_id, execution_id, (usd * 1000000)::bigint
           from spawn_cost_messages order by message_id",
        &[],
    )
    .expect("the cost record")
    .iter()
    .map(|row| (row.get(0), row.get(1), row.get(2)))
    .collect()
}

fn coverage_message_count(db: &mut postgres::Client) -> i64 {
    db.query_one("select count(*) from spawn_cost_messages", &[])
        .expect("the count")
        .get(0)
}

/// The 17 = 2 + 15 desensitised sample: two jobs with usage (both requests
/// name a model their usage reports differently), five whose source never
/// reached the native session, four the old node could read but sent no
/// usage for (one a retry), three whose terminal pushed nothing, and three
/// whose readable run failed, was cancelled or fell back. Each finished
/// inside the hour, a minute before `now`.
fn coverage_sample(db: &mut postgres::Client, now: i64, finished: i64) {
    coverage_node(db, "n252", "0.1.25");
    // 2 of 17: one priced message, one on a model no price names.
    for (job, message, model) in [
        ("agent-728-usage-priced", "msg-priced", "claude-sonnet-4-5"),
        (
            "agent-728-usage-unpriced",
            "msg-unpriced",
            "vendor/unknown-x",
        ),
    ] {
        coverage_job(
            db,
            job,
            "completed",
            Some(0),
            1,
            "claude-opus-5-5",
            finished,
        );
        coverage_usage(
            db,
            &format!("exec_{job}"),
            message,
            model,
            now - 120_000,
            1_000_000,
            message,
        );
    }
    // 5 missing because the node never reached the native session.
    for i in 0..5 {
        let job = format!("agent-728-screen-{i:02}");
        coverage_job(db, &job, "completed", Some(0), 1, "", finished);
        coverage_observe(db, &format!("exec_{job}"), "screen_only", &format!("s{i}"));
    }
    // 4 missing with a readable native session and no reason (one a retry).
    for i in 0..4 {
        let job = format!("agent-728-unknown-{i:02}");
        coverage_job(
            db,
            &job,
            "completed",
            Some(0),
            if i == 0 { 2 } else { 1 },
            "",
            finished,
        );
        coverage_observe(
            db,
            &format!("exec_{job}"),
            "session_enriched",
            &format!("k{i}"),
        );
    }
    // 3 missing with no execution at all: the terminal pushed nothing.
    for i in 0..3 {
        let job = format!("agent-728-noexec-{i:02}");
        coverage_job(db, &job, "completed", Some(0), 1, "", finished);
    }
    // 3 collection failures: a readable source whose run failed.
    for (i, state) in ["dead_letter", "cancelled", "fallback_local"]
        .iter()
        .enumerate()
    {
        let job = format!("agent-728-failed-{i:02}");
        let exit = if *state == "dead_letter" {
            Some(1)
        } else {
            None
        };
        coverage_job(db, &job, state, exit, 1, "", finished);
        coverage_observe(
            db,
            &format!("exec_{job}"),
            "session_enriched",
            &format!("f{i}"),
        );
    }
}

/// The summary of the sample: 17 finished, 2 with usage, 15 missing, and
/// the outcomes split out.
fn assert_coverage_summary(first: &Value) {
    assert_eq!(first["total"], json!(17), "{first}");
    assert_eq!(first["with_usage"], json!(2), "{first}");
    assert_eq!(first["missing"], json!(15), "{first}");
    assert_eq!(first["collected"], json!(1), "{first}");
    assert_eq!(first["collected_unpriced"], json!(1), "{first}");
    assert_eq!(first["not_provided"], json!(12), "{first}");
    assert_eq!(first["collection_failed"], json!(3), "{first}");
    assert_eq!(first["unpriced"], json!(1), "{first}");
    assert_eq!(first["model_mismatch"], json!(2), "{first}");
    assert_eq!(first["retried"], json!(1), "{first}");
    assert_eq!(
        first["reasons"],
        json!({"unsupported": 5, "unknown": 4, "no_execution": 3, "failed": 3}),
        "{first}"
    );
    assert_eq!(
        first["outcomes"],
        json!({"completed": 14, "failed": 1, "cancelled": 1, "fallback_local": 1}),
        "{first}"
    );
    assert_eq!(first["listed"], json!(17), "{first}");
    assert_eq!(first["truncated"], json!(false), "{first}");
}

/// Each row of the sample: recorded, unpriced and missing use read apart;
/// the two requests are mismatched; the no-execution job is still there.
fn assert_coverage_rows(first: &Value) {
    let rows = first["executions"].as_array().expect("rows");
    let row = |job: &str| {
        rows.iter()
            .find(|r| r["job"] == json!(job))
            .unwrap_or_else(|| panic!("no row for {job}: {first}"))
    };
    let recorded = row("agent-728-usage-priced");
    assert_eq!(recorded["coverage"], json!("collected"));
    assert_eq!(recorded["reason"], Value::Null);
    near(&recorded["estimate_usd"], 3.0, "the recorded estimate");
    assert_eq!(recorded["model_mismatch"], json!(true));
    assert_eq!(recorded["requested_model"], json!("claude-opus-5-5"));
    assert_eq!(recorded["reported_models"], json!(["claude-sonnet-4-5"]));
    let unpriced = row("agent-728-usage-unpriced");
    assert_eq!(unpriced["coverage"], json!("collected_unpriced"));
    assert_eq!(unpriced["unpriced_tokens"], json!(1_000_000));
    near(&unpriced["estimate_usd"], 0.0, "no priced message");
    assert_eq!(unpriced["model_mismatch"], json!(true));
    let screen = row("agent-728-screen-00");
    assert_eq!(screen["coverage"], json!("not_provided"));
    assert_eq!(screen["reason"], json!("unsupported"));
    assert_eq!(screen["estimate_usd"], Value::Null, "missing is not zero");
    assert_eq!(screen["has_execution"], json!(true));
    assert_eq!(row("agent-728-unknown-00")["reason"], json!("unknown"));
    assert_eq!(row("agent-728-unknown-00")["attempts"], json!(2));
    assert_eq!(
        row("agent-728-noexec-00")["has_execution"],
        json!(false),
        "a job whose terminal pushed nothing is still in the denominator"
    );
    assert_eq!(row("agent-728-noexec-00")["reason"], json!("no_execution"));
    assert_eq!(
        row("agent-728-failed-00")["coverage"],
        json!("collection_failed")
    );
    assert_eq!(row("agent-728-failed-00")["reason"], json!("failed"));
}

/// A late line of an execution that had none, timed hours before the
/// window, moves only its row; the earlier messages keep their execution
/// and amount, and every other row is unchanged.
fn assert_late_usage(
    store: &spawn_postgres::PostgresStore,
    db: &mut postgres::Client,
    since: i64,
    until: i64,
    now: i64,
    prices: &Value,
    first: &Value,
) {
    coverage_usage(
        db,
        "exec_agent-728-noexec-00",
        "msg-late",
        "claude-sonnet-4-5",
        now - 10 * 3_600_000,
        1_000_000,
        "late",
    );
    assert_eq!(store.cost_record(prices).expect("the late fold"), 1);
    let late = store
        .cost_coverage(since, until)
        .expect("coverage after it");
    let late_again = store.cost_coverage(since, until).expect("the same window");
    assert_eq!(late, late_again);
    assert_eq!(late["with_usage"], json!(3));
    assert_eq!(late["missing"], json!(14));
    assert_eq!(late["collected"], json!(2));
    assert_eq!(late["reasons"]["no_execution"], json!(2));
    let late_row = late["executions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["job"] == json!("agent-728-noexec-00"))
        .expect("the late row");
    assert_eq!(late_row["coverage"], json!("collected"));
    assert_eq!(late_row["reason"], Value::Null);
    assert_eq!(late_row["has_execution"], json!(true));
    near(&late_row["estimate_usd"], 3.0, "the late estimate");
    let after = coverage_messages(db);
    assert_eq!(after.len(), 3);
    assert!(after.contains(&(
        "msg-priced".to_string(),
        "exec_agent-728-usage-priced".to_string(),
        Some(3_000_000)
    )));
    assert!(after.contains(&(
        "msg-unpriced".to_string(),
        "exec_agent-728-usage-unpriced".to_string(),
        None
    )));
    for row in first["executions"].as_array().expect("rows") {
        if row["job"] == json!("agent-728-noexec-00") {
            continue;
        }
        let other = late["executions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["job"] == row["job"])
            .expect("the same row");
        assert_eq!(row, other, "row {} changed", row["job"]);
    }
}

#[test]
fn coverage_replays_the_17_2_15_sample_and_a_late_line_moves_one_row() {
    let (store, schema) = store("cost_coverage_17");
    let mut db = admin(&schema);
    let now = store.database_now_ms().expect("now");
    let until = now;
    let since = now - 3_600_000;
    coverage_sample(&mut db, now, now - 60_000);
    let prices = json!({"claude-sonnet-4-5": {
        "input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.3}});
    assert_eq!(store.cost_record(&prices).expect("the fold"), 2);
    // A replay records nothing twice: the message is global and keeps the
    // execution that first held it.
    assert_eq!(store.cost_record(&prices).expect("the replay"), 0);
    assert_eq!(coverage_messages(&mut db).len(), 2);
    let first = store.cost_coverage(since, until).expect("the coverage");
    let second = store.cost_coverage(since, until).expect("the same window");
    assert_eq!(first, second, "one fixed watermark answers identically");
    assert_eq!(
        coverage_message_count(&mut db),
        2,
        "coverage reads write nothing"
    );
    assert_coverage_summary(&first);
    assert_coverage_rows(&first);
    assert_late_usage(&store, &mut db, since, until, now, &prices, &first);
}

#[test]
fn coverage_caps_the_list_but_counts_every_job() {
    let (store, schema) = store("cost_coverage_cap");
    let mut db = admin(&schema);
    let now = store.database_now_ms().expect("now");
    coverage_node(&mut db, "n252", "0.1.25");
    db.batch_execute(&format!(
        "insert into spawn_remote_jobs
             (job_id, kind, state, spec, enqueued_at_ms, finished_at_ms, exit_code, node_id)
         select 'agent-728-cap-' || lpad(i::text, 4, '0'), 'agent', 'completed',
                '{{\"inputs\":{{\"engine\":\"claude\"}}}}'::jsonb, {now} - 3601000, {now} - 1000, 0,
                repeat('a', 64)
           from generate_series(1, 520) as s(i)"
    ))
    .expect("520 jobs");
    let coverage = store
        .cost_coverage(now - 3_600_000, now)
        .expect("the coverage");
    assert_eq!(coverage["total"], json!(520));
    assert_eq!(coverage["missing"], json!(520));
    assert_eq!(coverage["listed"], json!(500));
    assert_eq!(coverage["truncated"], json!(true));
    assert_eq!(coverage["executions"].as_array().map(Vec::len), Some(500));
}
