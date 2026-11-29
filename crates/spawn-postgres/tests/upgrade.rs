//! Migration in place: every start runs `sql/schema.sql` over whatever an
//! earlier install left, so a database from the first shape of every table
//! (tests/first-shapes.sql) must come out as a fresh one does.
//!
//! Views are not covered here: first-shapes.sql holds tables only, so every
//! view is created fresh, and a `create or replace view` that renames or
//! reorders an existing view's columns (42P16) passes. The gate's
//! rsi/scenarios/check-schema-upgrade.sh migrates the base's whole schema to
//! the candidate's for that.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`).

use postgres::Client;
use serde_json::json;
use spawn_core::event::{ENGINE, EventKind, GlobalPosition, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::port::{EventLog, StoreError};

mod common;
use common::{admin, first_shapes, store, url};
use spawn_postgres::PostgresStore;

/// Every column of the schema's tables, with what decides how a row reads:
/// position, type, nullability, default.
fn columns(client: &mut Client, schema: &str) -> Vec<String> {
    client
        .query(
            "select format('%s.%s #%s %s %s default %s', c.table_name, c.column_name,
                           c.ordinal_position, c.data_type, c.is_nullable,
                           coalesce(c.column_default, '-'))
               from information_schema.columns c
               join information_schema.tables t
                 on t.table_schema = c.table_schema and t.table_name = c.table_name
              where c.table_schema = $1 and t.table_type = 'BASE TABLE'
              order by 1",
            &[&schema],
        )
        .expect("read the columns")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Every check, key and reference of the schema's tables, without the
/// schema's own name (a definition qualifies names off the search path).
fn constraints(client: &mut Client, schema: &str) -> Vec<String> {
    client
        .query(
            "select format('%s %s %s', r.relname, c.conname, pg_get_constraintdef(c.oid))
               from pg_constraint c
               join pg_class r on r.oid = c.conrelid
               join pg_namespace n on n.oid = r.relnamespace
              where n.nspname = $1 and c.contype in ('c', 'u', 'p', 'f')
              order by 1",
            &[&schema],
        )
        .expect("read the constraints")
        .iter()
        .map(|row| row.get::<_, String>(0).replace(&format!("{schema}."), ""))
        .collect()
}

/// Every index (`create index if not exists` keeps an old definition), and
/// every function by signature, with how it runs.
fn indexes_and_functions(client: &mut Client, schema: &str) -> Vec<String> {
    // Read with neither schema on the search path: pg_get_indexdef leaves a
    // function in an index expression unqualified when its schema is on the
    // reader's search path, so the client's own schema (the upgraded one)
    // printed `spawn_experience_int(…)` and the fresh one
    // `<schema>.spawn_experience_int(…)` for the same index (the first
    // indexes that call a function, 2026-11-11).
    let mut read = client.transaction().expect("a transaction");
    read.batch_execute("set local search_path to pg_catalog")
        .expect("no schema on the search path");
    let rows = read
        .query(
            "select indexdef from pg_indexes where schemaname = $1
             union all
             select format('%s(%s) definer=%s %s', p.proname,
                           pg_get_function_identity_arguments(p.oid), p.prosecdef,
                           array_to_string(p.proconfig, ','))
               from pg_proc p join pg_namespace n on n.oid = p.pronamespace
              where n.nspname = $1
              order by 1",
            &[&schema],
        )
        .expect("read the indexes and functions");
    read.commit().expect("end the read");
    rows.iter()
        .map(|row| row.get::<_, String>(0).replace(schema, "<schema>"))
        .collect()
}

#[test]
fn the_first_shape_of_every_table_migrates_to_the_current_columns() {
    let (schema, mut client) = first_shapes("first_shapes");
    // Rows as the first installs wrote them.
    client
        .batch_execute(
            "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
                 values ('agent_one', 'session_one', 'claude', '{\"name\": \"message.received\"}', 1, 1000);
             insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action,
                                         created_at_ms)
                 values ('human', 'key_1', 'agent_one', 'session_one', '{\"type\": \"stop\"}', 1000);
             insert into spawn_grants (principal, agent_id) values ('someone', 'agent_one');
             insert into mission_missions (text, origin, created_at_ms, updated_at_ms)
                 values ('Ship it', 'human', 1000, 1000);
             insert into mission_residents (name, agent_id, session_id, charter, proposed_by,
                                            created_at_ms, updated_at_ms)
                 values ('core', 'agent_resident_core', 'session_resident_core', 'Owns the core',
                         'human', 1000, 1000);
             insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, created_by,
                                        created_at_ms, updated_at_ms)
                 values (1, 'resident', 'agent_resident_core', 'session_resident_core', 'Do it',
                         'human', 1000, 1000);",
        )
        .expect("rows of the first installs");

    let upgraded = PostgresStore::connect_in_schema_with_options(
        &url(),
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("migrate");
    let (_fresh, fresh_schema) = store("first_shapes_fresh");
    assert_eq!(
        columns(&mut client, &schema),
        columns(&mut client, &fresh_schema),
        "every column a fresh schema has, in the same place"
    );
    assert_eq!(
        constraints(&mut client, &schema),
        constraints(&mut client, &fresh_schema),
        "every check a fresh schema has"
    );
    assert_eq!(
        indexes_and_functions(&mut client, &schema),
        indexes_and_functions(&mut client, &fresh_schema),
        "every index and function a fresh schema has, and no other"
    );

    // The rows read through the code: the grant took the default scope, the
    // mission rows moved into the control stream with the columns added
    // since, and a migration again changes nothing.
    let mut client = admin(&schema);
    let scope: String = client
        .query_one(
            "select scope from spawn_grants where principal = 'someone'",
            &[],
        )
        .expect("the grant")
        .get(0);
    assert_eq!(scope, "all");
    let board = upgraded.mission_board(10).expect("the board reads");
    assert_eq!(board["missions"][0]["tasks"][0]["model"], "default");
    assert_eq!(board["missions"][0]["tasks"][0]["state"], "assigned");
    assert!(
        upgraded.delivery_rows().is_ok(),
        "the dispatcher's read works"
    );
    assert!(
        upgraded.gated_missions().is_ok(),
        "the integrator's read works"
    );
    let before = columns(&mut client, &schema);
    upgraded.migrate().expect("migrate again");
    assert_eq!(columns(&mut client, &schema), before);
}

/// The one-time `over_budget` backfill reads a logged overrun's task id as
/// the fold does, by PostgreSQL's bigint cast: an older writer's id padded
/// to 22 characters, in hex or with digit separators names the task, right
/// after the column is added and after a refold alike.
#[test]
fn the_over_budget_backfill_reads_a_logged_task_id_by_value() {
    let (store, schema) = store("upgrade_over_budget");
    let mission = store
        .mission_add("Budgeted", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    let mut client = admin(&schema);
    let assign = |store: &PostgresStore| {
        store
            .task_assign(mission, "ephemeral", "w", "brief", "default")
            .expect("assign")
    };
    let [padded, hexed] = [(); 2].map(|()| assign(&store));
    // A task of 19 digits, past the 18 a text match of the id took.
    client
        .batch_execute(
            "select setval(pg_get_serial_sequence('mission_tasks', 'id'), 1000000000000000000)",
        )
        .expect("widen the task ids");
    let wide = assign(&store);
    assert_eq!(wide, 1_000_000_000_000_000_001);
    // Each overrun spells its task's id another way the bigint cast takes.
    let tasks = [padded, hexed, wide];
    let spelled = [
        format!("{padded:0>22}"),
        format!("0x{hexed:x}"),
        "1_000_000_000_000_000_001".to_string(),
    ];
    for (task, id) in tasks.iter().zip(&spelled) {
        store.task_delivered(*task, 1).expect("delivered");
        store
            .integrator_record(&json!({"type": "task.over_budget", "id": id,
                                       "reason": "tool cap reached", "tool_calls": 6,
                                       "budget": {"tool_calls": 5}}))
            .expect("an overrun");
    }
    let over_budget = |client: &mut Client| -> Vec<bool> {
        tasks
            .iter()
            .map(|task| {
                client
                    .query_one(
                        "select over_budget from mission_tasks where id = $1",
                        &[task],
                    )
                    .expect("the task")
                    .get(0)
            })
            .collect()
    };
    assert_eq!(over_budget(&mut client), [true; 3], "the fold reads each");
    // A schema from before the column: the migration adds it and backfills,
    // past a logged overrun whose id is no bigint (it names no task).
    client
        .batch_execute(
            "alter table mission_tasks drop column over_budget;
             insert into spawn_events (agent_id, session_id, source, kind, session_seq,
                                       recorded_at_ms)
             select 'agent_control', 'session_control', 'control',
                    jsonb_build_object('name', 'control.recorded', 'detail',
                        jsonb_build_object('record', jsonb_build_object(
                            'type', 'task.over_budget', 'id', '99999999999999999999'))),
                    max(session_seq) + 1, 2000
               from spawn_events where session_id = 'session_control'",
        )
        .expect("drop the column, log an id past bigint");
    store.migrate().expect("migrate");
    assert_eq!(
        over_budget(&mut client),
        [true; 3],
        "the backfill reads each"
    );
    client
        .batch_execute(
            "delete from spawn_events where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'id' = '99999999999999999999';
             select spawn_control_refold()",
        )
        .expect("refold");
    assert_eq!(over_budget(&mut client), [true; 3], "and so does a refold");
}

/// `record` through `spawn_integrator_record` on `client`, waiting at most
/// 150 ms for a lock.
fn record_within(client: &mut Client, record: &serde_json::Value) -> Result<(), postgres::Error> {
    let mut transaction = client.transaction()?;
    transaction.batch_execute("set local lock_timeout = '150ms'")?;
    transaction.query_one("select spawn_integrator_record($1)", &[record])?;
    transaction.commit()
}

/// A record whose id is spelled another way the bigint cast takes still
/// takes the lock of the mission the writer and the fold act on, never key
/// 0: while another session holds only that mission's lock, it waits.
#[test]
fn an_accepted_id_spelling_takes_the_missions_advisory_lock() {
    let (store, schema) = store("upgrade_id_lock");
    let m = store
        .mission_add("Locked", &json!(["/tmp/source.git"]), "human")
        .expect("add");
    let t = store
        .task_assign(m, "ephemeral", "w", "brief", "default")
        .expect("assign");
    store.task_delivered(t, 1).expect("delivered");
    let records = [
        json!({"type": "task.over_budget", "id": format!("0x{t:x}"),
               "reason": "tool cap reached", "tool_calls": 6, "budget": {"tool_calls": 5}}),
        json!({"type": "objective.solved", "id": format!("0x{m:x}"), "objective": 1,
               "task": t, "scenario": "001.sh", "base": "b1", "log": "passes at the base"}),
    ];
    let mut holder = admin(&schema);
    let mut contender = admin(&schema);
    let mut held = holder.transaction().expect("begin");
    held.execute(
        "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
        &[&m],
    )
    .expect("the mission's lock");
    for record in &records {
        let error = record_within(&mut contender, record).expect_err("waits for the mission");
        let code = error.as_db_error().map(|db| db.code().code());
        assert_eq!(code, Some("55P03"), "{record}: {error}");
    }
    held.rollback().expect("release the mission's lock");
    for record in &records {
        record_within(&mut contender, record).expect("recorded");
    }
    let (state, over_budget): (String, bool) = contender
        .query_one(
            "select state, over_budget from mission_tasks where id = $1",
            &[&t],
        )
        .map(|row| (row.get(0), row.get(1)))
        .expect("the task");
    assert_eq!((state.as_str(), over_budget), ("cancelled", true));
}

fn insert_raw_kind_json(
    client: &mut Client,
    agent: &AgentId,
    session: &SessionId,
    kind_json: &str,
    seq: i64,
) -> i64 {
    client
        .query_one(
            "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
             values ($1, $2, 'claude', $3::text::jsonb, $4, 2000)
             returning id",
            &[&agent.as_str(), &session.as_str(), &kind_json, &seq],
        )
        .expect("insert raw spawn_events row")
        .get(0)
}

#[test]
fn unknown_future_event_kind_is_skipped_without_stalling_global_reads() {
    let (pg, schema) = store("upgrade_unknown_event_kind");
    let mut client = admin(&schema);
    let agent = AgentId::new("agent_upgrade_unknown").expect("agent");
    let session = SessionId::new("session_upgrade_unknown").expect("session");

    let first = pg
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: None,
            source: Source::Claude,
            source_event_id: Some("known-1".to_string()),
            kind: EventKind::MessageReceived,
        })
        .expect("append known 1");

    // Newer-release dotted event kinds stored before a rollback.
    insert_raw_kind_json(
        &mut client,
        &agent,
        &session,
        "{\"name\":\"future.v99_event\",\"detail\":{\"phase\":1,\"nested\":{\"ok\":true}}}",
        2,
    );
    insert_raw_kind_json(
        &mut client,
        &agent,
        &session,
        "{\"name\":\"future.rollback_unit\"}",
        3,
    );

    pg.append(NewEvent {
        agent_id: agent.clone(),
        session_id: session,
        execution_id: None,
        source: Source::Claude,
        source_event_id: Some("known-2".to_string()),
        kind: EventKind::TurnStopped {
            input_tokens: Some(12),
            output_tokens: Some(4),
        },
    })
    .expect("append known 2");

    // Batch fill continues past skipped unknown rows without losing known records.
    let batch = pg
        .read_global(GlobalPosition(0), 2)
        .expect("read_global skips unknown dotted events");
    let names: Vec<&str> = batch
        .iter()
        .map(|record| record.event.kind.name())
        .collect();
    assert_eq!(names, ["message.received", "turn.stopped"]);

    let tail = pg
        .read_global(first.record.position, 10)
        .expect("read_global from cursor skips intervening unknown rows");
    let tail_names: Vec<&str> = tail.iter().map(|record| record.event.kind.name()).collect();
    assert_eq!(tail_names, ["turn.stopped"]);

    let raw_count: i64 = client
        .query_one("select count(*) from spawn_events", &[])
        .expect("count rows")
        .get(0);
    assert_eq!(raw_count, 4);

    // A trailing unknown dotted event on an active session does not break `open_execution`.
    let exec_agent = AgentId::new("agent_upgrade_open_exec").expect("exec agent");
    let exec_session = SessionId::new("session_upgrade_open_exec").expect("exec session");
    pg.append(NewEvent {
        agent_id: exec_agent.clone(),
        session_id: exec_session.clone(),
        execution_id: Some(ExecutionId::new("exec_upgrade_open").expect("exec id")),
        source: Source::Bridge,
        source_event_id: Some("start-1".to_string()),
        kind: EventKind::ExecutionStarted {
            engine: ENGINE.to_string(),
            workspace: WorkspaceId::new("1:/workspaces/1").expect("ws"),
            command_id: CommandId(1),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: None,
        },
    })
    .expect("append execution.started");
    insert_raw_kind_json(
        &mut client,
        &exec_agent,
        &exec_session,
        "{\"name\":\"future.trailing_note\",\"detail\":{\"step\":1}}",
        2,
    );
    let open = pg
        .open_execution(&exec_session)
        .expect("open_execution stays unaffected")
        .expect("open execution remains visible");
    assert_eq!(open.event.kind.name(), "execution.started");
}

#[test]
fn corrupt_event_kind_rows_fail_closed_with_corrupt_error() {
    let (pg, schema) = store("upgrade_corrupt_event_kind");
    let mut client = admin(&schema);
    let agent = AgentId::new("agent_upgrade_corrupt").expect("agent");
    let session = SessionId::new("session_upgrade_corrupt").expect("session");

    // Syntactically malformed JSON is refused by PostgreSQL's `jsonb` boundary itself.
    let malformed = client.execute(
        "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
         values ($1, $2, 'claude', '{not-json'::jsonb, 1, 2000)",
        &[&agent.as_str(), &session.as_str()],
    );
    assert!(
        malformed.is_err(),
        "PostgreSQL jsonb must reject invalid JSON text"
    );

    let cases = [
        (
            "known event with wrong field type",
            "{\"name\":\"message.typed\",\"detail\":{\"command_id\":\"not-a-number\"}}",
        ),
        (
            "known event missing required detail fields",
            "{\"name\":\"tool.started\",\"detail\":{}}",
        ),
        (
            "known event grading.recorded missing record detail",
            "{\"name\":\"grading.recorded\",\"detail\":{}}",
        ),
        (
            "known event with invalid inner enum variant",
            "{\"name\":\"job.started\",\"detail\":{\"job_id\":\"j1\",\"kind\":\"bogus_kind\"}}",
        ),
        (
            "known event with inner enum variant matching outer name",
            "{\"name\":\"job.started\",\"detail\":{\"job_id\":\"j1\",\"kind\":\"job.started\"}}",
        ),
        ("non-object number", "42"),
        ("non-object array", "[\"message.received\"]"),
        ("non-object string", "\"message.received\""),
        ("non-object boolean", "true"),
        ("non-object null", "null"),
        ("missing name field", "{\"detail\":{}}"),
        ("non-string name field", "{\"name\":123,\"detail\":{}}"),
        ("null name field", "{\"name\":null}"),
        ("empty name", "{\"name\":\"\"}"),
        ("name without dot", "{\"name\":\"nodot\"}"),
        ("leading dot name", "{\"name\":\".leading\"}"),
        ("trailing dot name", "{\"name\":\"trailing.\"}"),
        ("double dot name", "{\"name\":\"a..b\"}"),
        ("uppercase name", "{\"name\":\"Future.Event\"}"),
        ("space/punctuation name", "{\"name\":\"BAD NAME!\"}"),
    ];
    for (idx, (label, kind_json)) in cases.iter().enumerate() {
        let seq = 10 + i64::try_from(idx).expect("seq");
        let id = insert_raw_kind_json(&mut client, &agent, &session, kind_json, seq);
        let decoded = pg.read_global(GlobalPosition(0), 20);
        client
            .execute("delete from spawn_events where id = $1", &[&id])
            .expect("delete corrupt row");
        assert!(
            matches!(decoded, Err(StoreError::Corrupt(_))),
            "{label} ({kind_json}) must return StoreError::Corrupt, got {decoded:?}"
        );
    }
}
