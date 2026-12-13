//! The dashboard's reads (`spawn serve`): the fleet board's times and
//! current tool, the fleet's health over its windows, and one task's texts
//! in full. The board and the health read through indexes of their own
//! (sql/schema.sql, "The dashboard's reads"); these cases pin what they
//! answer.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`).

use serde_json::{Value, json};
use spawn_core::event::{
    ArtifactRef, CheckpointReason, ENGINE, EndCause, EventKind, LaunchSummary, ModelProfile,
    NewEvent, SessionSeq, Source,
};
use spawn_core::id::{
    AgentId, BranchName, CommandId, CommitId, ExecutionId, SessionId, WorkspaceId,
};
use spawn_core::observation::{Confidence, Observation, SemanticState};
use spawn_core::port::{CommandQueue, EventLog};
use spawn_core::screen::ScreenState;
use spawn_postgres::{PostgresStore, role_url_with_passfile};

mod common;
use common::{admin, schema_url, store};

fn agent() -> AgentId {
    AgentId::new("agent_board").expect("valid agent")
}

fn session() -> SessionId {
    SessionId::new("session_board").expect("valid session")
}

fn event(
    execution: Option<&ExecutionId>,
    source: Source,
    key: Option<&str>,
    kind: EventKind,
) -> NewEvent {
    NewEvent {
        agent_id: agent(),
        session_id: session(),
        execution_id: execution.cloned(),
        source,
        source_event_id: key.map(str::to_string),
        kind,
    }
}

fn judged(state: SemanticState, seq: u64) -> NewEvent {
    event(
        None,
        Source::Observer,
        None,
        EventKind::ObservationRecorded {
            observation: Observation::basic(
                state,
                None,
                SessionSeq(seq),
                Confidence::new(0.5).expect("valid confidence"),
                "heuristic",
            ),
        },
    )
}

/// The board's row of the one session.
fn row(board: &Value) -> Value {
    board
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["session_id"] == "session_board"))
        .cloned()
        .expect("the session's row")
}

#[test]
fn the_board_dates_the_current_state_from_its_first_judgement_and_names_the_open_tool() {
    let (store, schema) = store("board_since");
    // Working, working, blocked, then working twice: the state began with
    // the fourth judgement. Each a few milliseconds apart, so times differ.
    for (seq, state) in [
        SemanticState::Working,
        SemanticState::Working,
        SemanticState::Blocked,
        SemanticState::Working,
        SemanticState::Working,
    ]
    .into_iter()
    .enumerate()
    {
        store
            .append(judged(state, seq as u64 + 1))
            .expect("append succeeds");
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let times: Vec<i64> = admin(&schema)
        .query(
            "select recorded_at_ms from spawn_events
              where event_name = 'observation.recorded' order by session_seq",
            &[],
        )
        .expect("the judgements")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(times.len(), 5);
    assert!(times[2] < times[3], "the blocked judgement is earlier");

    // A live execution with two tools started and the later one done: the
    // open one is the earlier.
    let execution = ExecutionId::new("exec_board").expect("valid execution");
    store
        .append(event(
            Some(&execution),
            Source::Bridge,
            Some("exec_board:started"),
            EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: WorkspaceId::new("1:/workspaces/1").expect("valid workspace"),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        ))
        .expect("append succeeds");
    for (key, kind) in [
        (
            "a:start",
            EventKind::ToolStarted {
                tool_name: "Bash".to_string(),
                tool_use_id: "a".to_string(),
                summary: Some("cargo test -p spawn-cli".to_string()),
                summary_whole: false,
            },
        ),
        (
            "b:start",
            EventKind::ToolStarted {
                tool_name: "Read".to_string(),
                tool_use_id: "b".to_string(),
                summary: None,
                summary_whole: false,
            },
        ),
        (
            "b:done",
            EventKind::ToolCompleted {
                tool_use_id: "b".to_string(),
                duration_ms: Some(1),
                output_preview: None,
            },
        ),
    ] {
        store
            .append(event(Some(&execution), Source::Claude, Some(key), kind))
            .expect("append succeeds");
    }

    let board = row(&store.fleet_board().expect("the board reads"));
    assert_eq!(board["state"], "WORKING");
    assert_eq!(board["state_since_ms"], json!(times[3]));
    assert_eq!(board["live"], true);
    assert_eq!(board["activity"]["current_tool"], "Bash");
    assert_eq!(
        board["activity"]["current_tool_summary"], "cargo test -p spawn-cli",
        "the open call's key input, from its tool.started"
    );
    assert_eq!(board["activity"]["tool_calls"], 2);
    assert!(
        board.get("last_input").is_none(),
        "the board sends what the page shows: {board}"
    );

    // The health reads its windows: five judgements by one model judge and
    // two tool calls in the last hour.
    let health = store.fleet_health().expect("the health reads");
    assert_eq!(health["last_hour"]["judgements"], 5);
    assert_eq!(health["last_hour"]["by_judge"], json!({"heuristic": 5}));
    assert_eq!(health["last_hour"]["tool_calls"], 2);
    assert_eq!(health["ladder_24h"]["rules"], 0);
    assert_eq!(health["ladder_24h"]["model"], 5);
    assert_eq!(health["live"], 1);
}

fn started() -> EventKind {
    EventKind::ExecutionStarted {
        engine: ENGINE.to_string(),
        workspace: WorkspaceId::new("1:/workspaces/1").expect("valid workspace"),
        command_id: CommandId(1),
        fork: None,
        model: ModelProfile::Default,
        transcript_from: None,
        launch: None,
    }
}

fn failed() -> EventKind {
    EventKind::TurnFailed {
        error: "overloaded".to_string(),
        status: Some(529),
        error_kind: None,
    }
}

#[test]
fn the_board_reads_the_live_turn_open_from_its_start_and_end_records_only() {
    let (store, schema) = store("board_turn");
    let execution = ExecutionId::new("exec_turn").expect("valid execution");
    let board = |store: &spawn_postgres::PostgresStore| {
        row(&store.fleet_board().expect("the board reads"))["activity"].clone()
    };
    let append = |key: &str, source: Source, kind: EventKind| {
        store
            .append(event(Some(&execution), source, Some(key), kind))
            .expect("append succeeds");
    };
    append("started", Source::Bridge, started());
    let activity = board(&store);
    assert_eq!(activity["turn_open"], false, "no turn began: {activity}");
    assert_eq!(activity["turn_at_ms"], Value::Null);

    append("m1", Source::Claude, EventKind::MessageReceived {});
    let received: i64 = admin(&schema)
        .query_one(
            "select recorded_at_ms from spawn_events where event_name = 'message.received'",
            &[],
        )
        .expect("the turn's start")
        .get(0);
    let activity = board(&store);
    assert_eq!(activity["turn_open"], true, "a turn began: {activity}");
    assert_eq!(activity["turn_at_ms"], json!(received));

    append(
        "t1",
        Source::Claude,
        EventKind::ToolStarted {
            tool_name: "Bash".to_string(),
            tool_use_id: "t1".to_string(),
            summary: None,
            summary_whole: false,
        },
    );
    assert_eq!(board(&store)["turn_open"], true, "a tool inside the turn");

    append(
        "s1",
        Source::Claude,
        EventKind::TurnStopped {
            input_tokens: None,
            output_tokens: None,
        },
    );
    assert_eq!(board(&store)["turn_open"], false, "the turn stopped");

    // What the execution records after its turn ended does not reopen it:
    // the Bridge's checkpoint of the turn's work (bridge.rs, rev-f F5) and
    // the engine's own notice that it waits for input.
    append(
        "c1",
        Source::Bridge,
        EventKind::ArtifactCommitted {
            reason: CheckpointReason::TurnStopped,
            artifact: ArtifactRef {
                project: "missions".to_string(),
                branch: BranchName::new("agent_board").expect("valid branch"),
                commit: CommitId::new(format!("{:040x}", 7)).expect("valid commit"),
            },
            files: Vec::new(),
        },
    );
    let activity = board(&store);
    assert_eq!(activity["last_event_name"], "artifact.committed");
    assert_eq!(
        activity["turn_open"], false,
        "a checkpoint after the stop: {activity}"
    );
    append(
        "n1",
        Source::Bridge,
        EventKind::ScreenObserved {
            state: spawn_core::screen::ScreenState::Ready,
            evidence: "❯".to_string(),
        },
    );
    let activity = board(&store);
    assert_eq!(activity["last_event_name"], "screen.observed");
    assert_eq!(
        activity["turn_open"], false,
        "a screen read after the stop: {activity}"
    );

    append("f1", Source::Claude, failed());
    append("m2", Source::Claude, EventKind::MessageReceived {});
    assert_eq!(board(&store)["turn_open"], true, "the next turn began");
    append("f2", Source::Claude, failed());
    assert_eq!(board(&store)["turn_open"], false, "a failed turn is over");
}

#[test]
fn a_turn_its_execution_left_open_is_not_the_next_executions_turn() {
    // An execution killed mid-turn leaves its message.received as the
    // session's latest turn record; the resumed one waits for its first
    // prompt (rev-f T1 on 770c4b0d).
    let (store, _schema) = store("board_turn_resumed");
    let killed = ExecutionId::new("exec_killed").expect("valid execution");
    let resumed = ExecutionId::new("exec_resumed").expect("valid execution");
    let append = |execution: &ExecutionId, key: &str, source: Source, kind: EventKind| {
        store
            .append(event(Some(execution), source, Some(key), kind))
            .expect("append succeeds");
    };
    append(&killed, "k:started", Source::Bridge, started());
    append(
        &killed,
        "k:m1",
        Source::Claude,
        EventKind::MessageReceived {},
    );
    let board = row(&store.fleet_board().expect("the board reads"));
    assert_eq!(board["activity"]["turn_open"], true, "mid-turn: {board}");
    append(
        &killed,
        "k:ended",
        Source::Bridge,
        EventKind::ExecutionEnded {
            cause: EndCause::Stopped,
            exit_code: None,
            signal: Some(9),
            evidence: None,
        },
    );
    let board = row(&store.fleet_board().expect("the board reads"));
    assert_eq!(board["live"], false);
    assert_eq!(
        board["activity"]["turn_open"],
        Value::Null,
        "no live execution"
    );
    assert_eq!(board["activity"]["turn_at_ms"], Value::Null);
    append(&resumed, "r:started", Source::Bridge, started());
    let board = row(&store.fleet_board().expect("the board reads"));
    assert_eq!(board["live"], true);
    assert_eq!(board["execution_id"], "exec_resumed");
    assert_eq!(
        board["activity"]["turn_open"], false,
        "its own turn has not begun: {board}"
    );
    assert_eq!(board["activity"]["turn_at_ms"], Value::Null);
}

#[test]
fn a_session_judged_one_state_only_is_in_it_since_its_first_judgement() {
    let (store, schema) = store("board_one_state");
    for seq in 1..=3 {
        store
            .append(judged(SemanticState::Waiting, seq))
            .expect("append succeeds");
    }
    let first: i64 = admin(&schema)
        .query_one(
            "select min(recorded_at_ms) from spawn_events where event_name = 'observation.recorded'",
            &[],
        )
        .expect("the first judgement")
        .get(0);
    let board = row(&store.fleet_board().expect("the board reads"));
    assert_eq!(board["state"], "WAITING");
    assert_eq!(board["state_since_ms"], json!(first));
    assert_eq!(board["activity"]["current_tool"], json!(null));
    assert_eq!(board["activity"]["current_tool_summary"], json!(null));
}

#[test]
fn a_tasks_texts_read_in_full_and_a_missing_task_reads_none() {
    let (store, _schema) = store("task_texts");
    let mission = store
        .mission_add("Texts", &json!([]), "human")
        .expect("add");
    let brief = format!("Title\n{}", "brief line\n".repeat(200));
    let task = store
        .task_assign(mission, "ephemeral", "w", &brief, "default")
        .expect("assign");
    store.task_delivered(task, 7).expect("delivered");
    let report = "report line\n".repeat(500);
    assert!(store.task_reported(task, &report).expect("reported"));

    let texts = store
        .task_texts(task)
        .expect("the texts read")
        .expect("the task");
    assert_eq!(texts["id"], task);
    assert_eq!(texts["mission_id"], mission);
    assert_eq!(texts["brief"], brief.as_str(), "the whole brief");
    assert_eq!(texts["report"], report.as_str(), "the whole report");
    assert_eq!(texts["review_note"], json!(null));
    assert!(texts["updated_at_ms"].as_i64().is_some());
    assert_eq!(store.task_texts(task + 1000).expect("reads"), None);
}

#[test]
fn the_label_facts_carry_each_sessions_latest_task_and_the_open_ones() {
    let (store, _schema) = store("label_facts");
    let mission = store
        .mission_add(
            "Owner work on Spawn: changes the owner reviews.",
            &json!(["/x/spawn.git"]),
            "human",
        )
        .expect("add");
    let brief = format!(
        "Owner work on Spawn: a report that is still a draft is not taken.\n{}",
        "more\n".repeat(300)
    );
    // A worker's one task, closed: still its session's latest.
    let closed = store
        .task_assign(mission, "ephemeral", "draft_report", &brief, "default")
        .expect("assign");
    store.task_cancel(closed).expect("cancel");
    // A resident's old task, closed, and its newer one, open: only the newer.
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let old = store
        .task_assign(mission, "resident", "core", "Old work.", "default")
        .expect("assign");
    store.task_cancel(old).expect("cancel");
    let open = store
        .task_assign(mission, "resident", "core", "New work.", "default")
        .expect("assign");

    let facts = store.label_facts().expect("the facts read");
    let row = facts["missions"]
        .as_array()
        .expect("missions")
        .iter()
        .find(|row| row["id"] == mission)
        .expect("the mission")
        .clone();
    assert_eq!(
        row["text"],
        "Owner work on Spawn: changes the owner reviews."
    );
    assert_eq!(row["sources"], json!(["/x/spawn.git"]));
    assert_eq!(row["gate"], json!(null));
    let ids: Vec<i64> = row["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .filter_map(|task| task["id"].as_i64())
        .collect();
    assert_eq!(
        ids,
        [closed, open],
        "the latest of each session, and the open one"
    );
    let task = &row["tasks"][0];
    assert_eq!(task["state"], "cancelled");
    let start = task["brief"].as_str().expect("a brief");
    assert!(brief.starts_with(start), "the brief's start");
    assert_eq!(start.chars().count(), 600, "only its start");
    assert!(
        task.get("report").is_none(),
        "no report: a label never reads it"
    );
    let residents = facts["residents"].as_array().expect("residents");
    assert!(residents.iter().any(|resident| resident["name"] == "core"));
    assert!(facts["inputs"].is_array(), "the latest inputs");
}

/// Issue #79: the board (`/api/fleet`) and `spawn fleet` show what the
/// latest execution was launched with, its relay's address, models and
/// Claude Code directory, and nothing else a record may hold. A start
/// recorded before the summary was kept reads null.
#[test]
fn the_fleet_shows_each_sessions_launch_without_secrets() {
    let (store, schema) = store("board_launch");
    let fleet_row =
        |store: &spawn_postgres::PostgresStore| row(&store.fleet_json().expect("the fleet reads"));
    let first = ExecutionId::new("exec_launch_1").expect("valid execution");
    store
        .append(event(Some(&first), Source::Bridge, Some("s1"), started()))
        .expect("append succeeds");
    assert_eq!(
        row(&store.fleet_board().expect("board"))["launch"],
        Value::Null
    );
    assert_eq!(fleet_row(&store)["launch"], Value::Null);
    store
        .append(event(
            Some(&first),
            Source::Bridge,
            Some("e1"),
            EventKind::ExecutionEnded {
                cause: EndCause::Exited,
                exit_code: Some(0),
                signal: None,
                evidence: None,
            },
        ))
        .expect("append succeeds");

    let second = ExecutionId::new("exec_launch_2").expect("valid execution");
    let EventKind::ExecutionStarted {
        engine,
        workspace,
        fork,
        model,
        transcript_from,
        ..
    } = started()
    else {
        unreachable!()
    };
    store
        .append(event(
            Some(&second),
            Source::Bridge,
            Some("s2"),
            EventKind::ExecutionStarted {
                engine,
                workspace,
                command_id: CommandId(2),
                fork,
                model,
                transcript_from,
                launch: Some(LaunchSummary {
                    relay_url: Some("http://127.0.0.1:8791".to_string()),
                    model: Some("claude-opus-5-5".to_string()),
                    small_model: Some("deepseek-flash".to_string()),
                    config_dir: Some("/data/fleet-claude".to_string()),
                }),
            },
        ))
        .expect("append succeeds");
    let expected = json!({
        "relay_url": "http://127.0.0.1:8791",
        "model": "claude-opus-5-5",
        "small_model": "deepseek-flash",
        "config_dir": "/data/fleet-claude",
    });
    let board = row(&store.fleet_board().expect("board"));
    assert_eq!(board["launch"], expected, "{board}");
    assert_eq!(board["execution_id"], "exec_launch_2");
    assert_eq!(fleet_row(&store)["launch"], expected);

    // A key the summary does not have is never shown, whatever a record
    // holds.
    admin(&schema)
        .batch_execute(
            "alter table spawn_events disable trigger user;
             update spawn_events
                set kind = jsonb_set(kind, '{detail,launch,token}', '\"sk-made-up\"')
              where event_name = 'execution.started' and execution_id = 'exec_launch_2';
             alter table spawn_events enable trigger user;",
        )
        .expect("plant a key");
    let board = store.fleet_board().expect("board").to_string();
    assert!(!board.contains("sk-made-up"), "{board}");
    let fleet = store.fleet_json().expect("fleet").to_string();
    assert!(!fleet.contains("sk-made-up"), "{fleet}");
    assert_eq!(
        row(&store.fleet_board().expect("board"))["launch"],
        expected
    );
}

/// Whether the board, read by `store`, reads the session's engine watched.
fn watched(store: &PostgresStore) -> bool {
    row(&store.fleet_board().expect("the board reads"))["watched"] == true
}

/// The Bridge's session lock as a Bridge named `worker` takes it
/// (`command_queue.rs`, `WORKER_LOCK`), in `client`'s schema; true when
/// taken.
fn bridge_lock(client: &mut postgres::Client, worker: &str) -> bool {
    client
        .query_one(
            "select pg_try_advisory_lock(1399957338, hashtext(current_schema() || ':bridge:' || $1))",
            &[&worker],
        )
        .expect("the lock")
        .get(0)
}

#[test]
fn an_execution_is_watched_only_by_the_lock_holders_own_check_that_saw_it_run() {
    let (store, schema) = store("board_watched");
    let execution = ExecutionId::new("exec_watched").expect("valid execution");
    store
        .append(event(
            Some(&execution),
            Source::Bridge,
            Some("s1"),
            started(),
        ))
        .expect("append succeeds");
    // A worker the dispatcher reads facts of, run by the same Bridge.
    let worker_execution = ExecutionId::new("exec_worker_watched").expect("valid execution");
    store
        .append(NewEvent {
            agent_id: AgentId::new("agent_worker_watched").expect("valid agent"),
            session_id: SessionId::new("session_worker_watched").expect("valid session"),
            ..event(
                Some(&worker_execution),
                Source::Bridge,
                Some("w1"),
                started(),
            )
        })
        .expect("append succeeds");
    let dispatch_watched = |store: &PostgresStore| {
        store
            .dispatch_facts()
            .expect("the dispatcher's facts")
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["session_id"] == "session_worker_watched")
                    .cloned()
            })
            .expect("the worker's facts")["watched"]
            == true
    };
    assert!(!watched(&store), "no Bridge runs");

    // A Bridge that took its name holds its lock before it replayed the
    // log or looked up a runner: it vouches for nothing yet.
    let bridge = schema.store();
    let (ownership, _) = bridge
        .recover_worker("spawn-worker")
        .expect("the Bridge takes its name");
    assert!(!watched(&store), "no engine check yet");
    // Its first pass found the engine gone and is ending it (or its final
    // checkpoint fails): the check it commits does not list it, so the row
    // still open in the log is no live engine, whichever moment it is read.
    bridge
        .record_engine_check("spawn-worker", &[])
        .expect("a check that saw it gone");
    assert!(!watched(&store), "a check that did not see it run");
    bridge
        .record_engine_check("spawn-worker", std::slice::from_ref(&execution))
        .expect("a check that saw it run");
    assert!(watched(&store), "its own check saw it run");
    assert!(
        !dispatch_watched(&store),
        "the dispatcher: not the worker, which it did not see"
    );
    bridge
        .record_engine_check(
            "spawn-worker",
            &[execution.clone(), worker_execution.clone()],
        )
        .expect("a check that saw both run");
    assert!(watched(&store));
    assert!(
        dispatch_watched(&store),
        "the dispatcher reads the same fact"
    );
    // A check vouches for the executions it saw run, never another's.
    bridge
        .record_engine_check("spawn-worker", std::slice::from_ref(&worker_execution))
        .expect("a check that saw only the worker run");
    assert!(
        !watched(&store),
        "the board: not an execution it did not see"
    );
    assert!(dispatch_watched(&store));
    bridge
        .record_engine_check("spawn-worker", std::slice::from_ref(&execution))
        .expect("a check that saw it run");

    // The dashboard reads it as its read-only login, which may run no
    // shard function, and the dispatcher's facts read the same fact.
    let login = role_url_with_passfile(&schema_url(&schema), "spawn_reader", None)
        .expect("the reader's URL");
    let reader =
        PostgresStore::connect_with_options(&login, &spawn_postgres::ConnectOptions::default())
            .expect("log in");
    assert!(watched(&reader), "the reader sees it");

    // Its check expires: a hung Bridge stops counting.
    let mut admin_client = admin(&schema);
    admin_client
        .execute(
            "update spawn_bridge_shards set checked_ms = spawn_now_ms() - 120001",
            &[],
        )
        .expect("age the check");
    assert!(!watched(&store), "an expired check");
    bridge
        .record_engine_check("spawn-worker", std::slice::from_ref(&execution))
        .expect("record");
    assert!(watched(&store));
    drop(ownership);
}

#[test]
fn a_fresh_check_never_vouches_for_an_execution_whose_end_is_under_way() {
    // PR #352 round 3 review: an end that stalled while the last check was
    // fresh and its Bridge still held the lock read watched, with input
    // open. An end under way in the log is no engine to vouch for, whatever
    // the check's age.
    let (store, schema) = store("board_ending");
    let execution = ExecutionId::new("exec_ending").expect("valid execution");
    store
        .append(event(
            Some(&execution),
            Source::Bridge,
            Some("s1"),
            started(),
        ))
        .expect("append succeeds");
    let worker_session = SessionId::new("session_worker_ending").expect("valid session");
    let worker_agent = AgentId::new("agent_worker_ending").expect("valid agent");
    let worker_execution = ExecutionId::new("exec_worker_ending").expect("valid execution");
    let worker_event = |key: &str, kind: EventKind| NewEvent {
        agent_id: worker_agent.clone(),
        session_id: worker_session.clone(),
        ..event(Some(&worker_execution), Source::Bridge, Some(key), kind)
    };
    store
        .append(worker_event("w1", started()))
        .expect("append succeeds");
    let dispatch_watched = |store: &PostgresStore| {
        store
            .dispatch_facts()
            .expect("the dispatcher's facts")
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["session_id"] == "session_worker_ending")
                    .cloned()
            })
            .expect("the worker's facts")["watched"]
            == true
    };
    let bridge = schema.store();
    let (ownership, _) = bridge
        .recover_worker("spawn-worker")
        .expect("the Bridge takes its name");
    bridge
        .record_engine_check(
            "spawn-worker",
            &[execution.clone(), worker_execution.clone()],
        )
        .expect("a check that saw both run");
    assert!(watched(&store) && dispatch_watched(&store));

    store
        .append(event(
            Some(&execution),
            Source::Bridge,
            Some("x1"),
            EventKind::ExecutionEndStalled {
                cause: EndCause::Lost,
                exit_code: None,
                failures: 2,
                error: "the final checkpoint failed".to_string(),
            },
        ))
        .expect("append succeeds");
    let row = row(&store.fleet_board().expect("the board reads"));
    assert!(row["end_stalled_at_ms"].is_i64(), "{row}");
    assert_eq!(row["watched"], false, "a stalled end, its check fresh");
    assert!(dispatch_watched(&store), "the other execution still is");

    store
        .append(worker_event("x2", EventKind::ExecutionUnmounting {}))
        .expect("append succeeds");
    assert!(!dispatch_watched(&store), "an end unmounting its work");
    drop(ownership);
}

#[test]
fn a_killed_or_replaced_bridges_check_vouches_for_nothing() {
    let (store, schema) = store("board_replaced");
    let execution = ExecutionId::new("exec_replaced").expect("valid execution");
    store
        .append(event(
            Some(&execution),
            Source::Bridge,
            Some("s1"),
            started(),
        ))
        .expect("append succeeds");
    let bridge = schema.store();
    let (ownership, _) = bridge
        .recover_worker("spawn-worker")
        .expect("the Bridge takes its name");
    bridge
        .record_engine_check("spawn-worker", std::slice::from_ref(&execution))
        .expect("a check that saw it run");
    assert!(watched(&store));
    let mut admin_client = admin(&schema);

    // The Bridge is killed (SIGKILL, a lost host): its connection dies with
    // its lock; its row and its last check stay.
    let killed: i64 = admin_client
        .query_one(
            "select count(pg_terminate_backend(l.pid)) from pg_locks l
              where l.locktype = 'advisory' and l.classid = 1399957338::oid and l.granted
                and l.database = (select oid from pg_database where datname = current_database())",
            &[],
        )
        .expect("kill the Bridge's connection")
        .get(0);
    assert_eq!(killed, 1, "one Bridge connection");
    drop(ownership);
    drop(bridge);
    let checked: Option<i64> = admin_client
        .query_one(
            "select checked_ms from spawn_bridge_shards where worker = 'spawn-worker'",
            &[],
        )
        .expect("its row stays")
        .get(0);
    assert!(checked.is_some(), "its last check stays on its row");
    assert!(!watched(&store), "nobody holds the lock");

    // PR #352 review round 2: the replacement takes the lock in one call
    // and registers in the next. Between them, the old check matches the
    // lock's key but not its holder: it vouches for nothing.
    let mut replacement = admin(&schema);
    assert!(bridge_lock(&mut replacement, "spawn-worker"));
    assert!(
        !watched(&store),
        "the old Bridge's check is no check of the new lock holder"
    );
    // PR #352 round 3 review: PostgreSQL gave the dead Bridge's backend pid
    // to the replacement, which holds the lock and has not registered: the
    // old check names the holder's pid, not its start, so it vouches for
    // nothing, before registration as after.
    replacement
        .execute(
            "update spawn_bridge_shards set checked_pid = pg_backend_pid(), checked_ms = spawn_now_ms()
              where worker = 'spawn-worker'",
            &[],
        )
        .expect("the pid reused");
    assert!(
        !watched(&store),
        "a reused pid is another backend: its start differs"
    );
    // A check the holder itself wrote is cleared when it registers.
    replacement
        .execute(
            "update spawn_bridge_shards
                set checked_backend_start = (select backend_start from pg_stat_activity
                                              where pid = pg_backend_pid())
              where worker = 'spawn-worker'",
            &[],
        )
        .expect("the holder's own check");
    assert!(watched(&store), "the holder's own check vouches");
    replacement
        .execute(
            "select spawn_register_bridge_shard('spawn-worker', 0, 1,
                    (select lock_key from spawn_bridge_shards where worker = 'spawn-worker'))",
            &[],
        )
        .expect("the replacement registers");
    assert!(!watched(&store), "registering clears any check");
    replacement
        .query("select pg_advisory_unlock_all()", &[])
        .expect("unlock");
    // Registered, the replacement vouches only after its own first check.
    let next = schema.store();
    let (ownership, _) = next
        .recover_worker("spawn-worker")
        .expect("the replacement takes the name");
    assert!(!watched(&store), "taking the name clears the old check");
    next.record_engine_check("spawn-worker", std::slice::from_ref(&execution))
        .expect("record");
    assert!(watched(&store));
    drop(ownership);
    assert!(!watched(&store), "its ownership let go");
}

#[test]
fn the_board_carries_the_turn_the_open_call_and_the_end_its_bridge_recorded() {
    let (store, schema) = store("board_end");
    let board = |store: &PostgresStore| row(&store.fleet_board().expect("board"));
    let at = |name: &str| -> (i64, i64) {
        let row = admin(&schema)
            .query_one(
                "select recorded_at_ms, session_seq from spawn_events
                  where session_id = 'session_board' and event_name = $1
                  order by session_seq desc limit 1",
                &[&name],
            )
            .expect("the record");
        (row.get(0), row.get(1))
    };
    let first = ExecutionId::new("exec_end_1").expect("valid execution");
    let append = |execution: &ExecutionId, key: &str, kind: EventKind| {
        store
            .append(event(Some(execution), Source::Bridge, Some(key), kind))
            .expect("append succeeds");
    };
    append(&first, "s1", started());
    let fresh = board(&store);
    assert_eq!(fresh["ended"], Value::Null, "{fresh}");
    assert_eq!(fresh["end_stalled_at_ms"], Value::Null);
    assert_eq!(fresh["activity"]["turn_seq"], Value::Null, "no turn began");

    // The turn's place in the session and the open call's start.
    append(&first, "m1", EventKind::MessageReceived {});
    append(
        &first,
        "t1",
        EventKind::ToolStarted {
            tool_name: "Bash".to_string(),
            tool_use_id: "t1".to_string(),
            summary: None,
            summary_whole: false,
        },
    );
    let (_, turn_seq) = at("message.received");
    let (tool_at, _) = at("tool.started");
    let activity = board(&store)["activity"].clone();
    assert_eq!(activity["turn_seq"], json!(turn_seq), "{activity}");
    assert_eq!(activity["current_tool"], "Bash");
    assert_eq!(activity["current_tool_at_ms"], json!(tool_at), "{activity}");

    // Its end keeps failing: the work stays mounted.
    append(
        &first,
        "x1",
        EventKind::ExecutionEndStalled {
            cause: EndCause::Lost,
            exit_code: None,
            failures: 2,
            error: "the final checkpoint failed".to_string(),
        },
    );
    let (stalled_at, _) = at("execution.end_stalled");
    let stalled = board(&store);
    assert_eq!(stalled["end_stalled_at_ms"], json!(stalled_at), "{stalled}");
    assert_eq!(stalled["ended"], Value::Null, "still running");

    // The Bridge ends it: lost, with what it saw.
    let evidence = "its terminal spawn-exec_end_1 is gone; its runner wrote no exit status";
    append(
        &first,
        "e1",
        EventKind::ExecutionEnded {
            cause: EndCause::Lost,
            exit_code: None,
            signal: None,
            evidence: Some(evidence.to_string()),
        },
    );
    let lost = board(&store);
    assert_eq!(lost["live"], false);
    assert_eq!(
        lost["ended"],
        json!({"cause": "lost", "exit_code": null, "signal": null, "evidence": evidence}),
        "{lost}"
    );
    assert_eq!(
        lost["end_stalled_at_ms"],
        Value::Null,
        "an ended run stalls no more"
    );
    assert_eq!(lost["activity"]["turn_seq"], Value::Null, "no live turn");
    assert_eq!(lost["activity"]["current_tool_at_ms"], Value::Null);

    // The next execution's own end, a kill, replaces it.
    let second = ExecutionId::new("exec_end_2").expect("valid execution");
    append(&second, "s2", started());
    assert_eq!(board(&store)["ended"], Value::Null, "running again");
    append(
        &second,
        "e2",
        EventKind::ExecutionEnded {
            cause: EndCause::Exited,
            exit_code: None,
            signal: Some(9),
            evidence: None,
        },
    );
    assert_eq!(
        board(&store)["ended"],
        json!({"cause": "exited", "exit_code": null, "signal": 9, "evidence": null})
    );
}

#[test]
fn the_board_names_the_delivered_task_a_person_may_move_and_none_once_it_moved() {
    let (store, _schema) = store("board_task");
    let execution = ExecutionId::new("exec_board").expect("valid execution");
    store
        .append(event(
            Some(&execution),
            Source::Bridge,
            Some("s1"),
            started(),
        ))
        .expect("append succeeds");
    let board = |store: &PostgresStore| row(&store.fleet_board().expect("board"));
    assert_eq!(
        board(&store)["delivered_task"],
        Value::Null,
        "it holds none"
    );

    // A worker's delivered task is the one a person may restart or
    // reassign; once reassigned, its old session holds none.
    let mission = store.mission_add("Work", &json!([]), "human").expect("add");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "moved",
            "Do the work and report.",
            "cheap",
        )
        .expect("assign");
    store.task_delivered(task, 1).expect("delivered");
    let worker_session = format!("session_worker_moved_{task}");
    store
        .append(NewEvent {
            agent_id: AgentId::new(format!("agent_worker_moved_{task}")).expect("valid agent"),
            session_id: SessionId::new(worker_session.clone()).expect("valid session"),
            execution_id: Some(ExecutionId::new("exec_moved").expect("valid execution")),
            source: Source::Bridge,
            source_event_id: Some("s1".to_string()),
            kind: started(),
        })
        .expect("append succeeds");
    let worker_row = |store: &PostgresStore| {
        store
            .fleet_board()
            .expect("board")
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["session_id"] == worker_session.as_str())
            })
            .cloned()
            .expect("the worker's row")
    };
    assert_eq!(
        worker_row(&store)["delivered_task"],
        json!({"id": task, "may_reassign": true})
    );
    assert_eq!(
        board(&store)["delivered_task"],
        Value::Null,
        "not the board's task"
    );
    store
        .task_reassign(task, Some("stuck"))
        .expect("reassigned");
    assert_eq!(
        worker_row(&store)["delivered_task"],
        Value::Null,
        "its task went to a fresh worker"
    );
}

/// PR #352 review: a gated mission closed `done` keeps its delivered task.
/// Restart takes it and reassign refuses it (55000, "may not be assigned
/// again"), so the board offers the restart alone, by the reassign's own
/// rule, read as the dashboard's reader.
#[test]
fn a_task_a_closed_gated_mission_keeps_may_be_restarted_never_reassigned() {
    let (store, schema) = store("board_gated");
    let mission = store.mission_add("Work", &json!([]), "human").expect("add");
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
        .expect("a gate");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "kept",
            "Do the work and report.",
            "cheap",
        )
        .expect("assign");
    store.task_delivered(task, 1).expect("delivered");
    let worker_session = format!("session_worker_kept_{task}");
    store
        .append(NewEvent {
            agent_id: AgentId::new(format!("agent_worker_kept_{task}")).expect("valid agent"),
            session_id: SessionId::new(worker_session.clone()).expect("valid session"),
            execution_id: Some(ExecutionId::new("exec_kept").expect("valid execution")),
            source: Source::Bridge,
            source_event_id: Some("s1".to_string()),
            kind: started(),
        })
        .expect("append succeeds");
    let login = role_url_with_passfile(&schema_url(&schema), "spawn_reader", None)
        .expect("the reader's URL");
    let reader =
        PostgresStore::connect_with_options(&login, &spawn_postgres::ConnectOptions::default())
            .expect("log in");
    let worker_row = || {
        reader
            .fleet_board()
            .expect("the reader reads the board")
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["session_id"] == worker_session.as_str())
            })
            .cloned()
            .expect("the worker's row")
    };
    assert_eq!(
        worker_row()["delivered_task"],
        json!({"id": task, "may_reassign": true}),
        "an open mission: both moves"
    );
    store
        .mission_close(mission, "done", "shipped")
        .expect("closed done");
    assert_eq!(
        worker_row()["delivered_task"],
        json!({"id": task, "may_reassign": false}),
        "closed done, gated: the task stays, restart only"
    );
    let refused = store
        .task_reassign(task, Some("stuck"))
        .expect_err("the reassign refuses it");
    assert!(
        refused.to_string().contains("may not be assigned again"),
        "{refused}"
    );
    store
        .task_restart(task, Some("stuck"))
        .expect("the restart takes it");
}

/// PR #352 review round 2: a question tool left open by a failed turn is
/// no open call of the next turn; a judgement moves neither the last
/// record's name nor its time; the latest screen reading is on the row.
#[test]
fn a_turns_end_closes_its_calls_and_a_judgement_moves_no_clock() {
    let (store, _schema) = store("board_scope");
    let execution = ExecutionId::new("exec_scope").expect("valid execution");
    let append = |key: &str, kind: EventKind| {
        store
            .append(event(Some(&execution), Source::Bridge, Some(key), kind))
            .expect("append succeeds");
    };
    let tool = |name: &str, id: &str| EventKind::ToolStarted {
        tool_name: name.to_string(),
        tool_use_id: id.to_string(),
        summary: None,
        summary_whole: false,
    };
    let activity = || row(&store.fleet_board().expect("board"))["activity"].clone();
    append("s1", started());
    append("m1", EventKind::MessageReceived {});
    append("q1", tool("AskUserQuestion", "q1"));
    assert_eq!(
        activity()["current_tool"],
        "AskUserQuestion",
        "asked in this turn"
    );
    append("f1", failed());
    assert_eq!(
        activity()["current_tool"],
        Value::Null,
        "the failed turn closed it"
    );
    append("m2", EventKind::MessageReceived {});
    assert_eq!(
        activity()["current_tool"],
        Value::Null,
        "not the new turn's call"
    );
    append("b2", tool("Bash", "b2"));
    assert_eq!(activity()["current_tool"], "Bash");

    append(
        "r2",
        EventKind::ScreenObserved {
            state: ScreenState::Busy,
            evidence: "esc to interrupt".to_string(),
        },
    );
    let before = activity();
    assert_eq!(before["screen_state"], "busy", "{before}");
    assert_eq!(before["last_event_name"], "screen.observed");
    // A later millisecond, so a clock that read the judgement would move.
    std::thread::sleep(std::time::Duration::from_millis(5));
    store
        .append(judged(SemanticState::Working, 6))
        .expect("a judgement");
    let after = activity();
    assert_eq!(after["last_event_name"], before["last_event_name"]);
    assert_eq!(
        after["last_event_at_ms"], before["last_event_at_ms"],
        "a judgement is no record of the engine"
    );
}

/// The idle supervisor's standing `attention: true` is its opinion, not a fact
/// a person must answer. The live board of 2026-12-05 flagged it while
/// `/api/attention` was empty, so the mark opened onto nothing. A turn still
/// running, a tool call still open, or a permission on its screen is a fact
/// and stays flagged; a worker's flag is untouched.
#[test]
fn an_idle_supervisor_with_nothing_pending_is_not_flagged() {
    let (store, _schema) = store("board_idle_supervisor");
    let execution = ExecutionId::new("exec_idle_supervisor").expect("valid execution");
    let supervisor = NewEvent {
        agent_id: AgentId::new("agent_supervisor").expect("valid agent"),
        session_id: SessionId::new("session_idle_supervisor").expect("valid session"),
        ..event(Some(&execution), Source::Bridge, None, started())
    };
    let append = |key: &str, kind: EventKind| {
        store
            .append(NewEvent {
                source_event_id: Some(key.to_string()),
                kind,
                ..supervisor.clone()
            })
            .expect("append succeeds");
    };
    let flag = |session: &str| {
        store
            .fleet_board()
            .expect("the board reads")
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["session_id"] == session)
                    .cloned()
            })
            .expect("the row")
    };

    // Waiting at its prompt, the judge's standing opinion set, nothing open.
    append("s1", started());
    append("m1", EventKind::MessageReceived {});
    append(
        "e1",
        EventKind::TurnStopped {
            input_tokens: None,
            output_tokens: None,
        },
    );
    append(
        "r1",
        EventKind::ScreenObserved {
            state: ScreenState::Ready,
            evidence: "❯".to_string(),
        },
    );
    let mut opinion = Observation::basic(
        SemanticState::Waiting,
        Some(spawn_core::observation::WaitReason::WaitingForUserInput),
        SessionSeq(1),
        Confidence::new(0.5).expect("valid confidence"),
        "jev",
    );
    opinion.attention = true;
    opinion.attention_reason = Some("needs_human".to_string());
    store
        .append(NewEvent {
            source: Source::Observer,
            kind: EventKind::ObservationRecorded {
                observation: opinion.clone(),
            },
            ..supervisor.clone()
        })
        .expect("the judgement");
    let idle = flag("session_idle_supervisor");
    assert_eq!(idle["attention"], false, "nothing is pending: {idle}");
    assert!(
        idle["attention_since_ms"].is_null(),
        "a cleared flag has no clock: {idle}"
    );

    // A permission dialog is a fact: the flag and its clock come back.
    append(
        "p1",
        EventKind::ScreenObserved {
            state: ScreenState::Permission,
            evidence: "allow?".to_string(),
        },
    );
    let asking = flag("session_idle_supervisor");
    assert_eq!(asking["attention"], true, "a permission waits: {asking}");
    assert!(
        asking["attention_since_ms"].is_number(),
        "the clock starts with the flag: {asking}"
    );

    // Back to idle, then a turn opens: that is a fact too.
    append(
        "r2",
        EventKind::ScreenObserved {
            state: ScreenState::Ready,
            evidence: "❯".to_string(),
        },
    );
    assert_eq!(
        flag("session_idle_supervisor")["attention"],
        false,
        "idle again"
    );
    append("m2", EventKind::MessageReceived {});
    assert_eq!(
        flag("session_idle_supervisor")["attention"],
        true,
        "its turn is open"
    );
}

/// Only the supervisor's idle opinion is dropped. A worker carrying the same
/// `attention: true` with nothing open stays flagged: that flag is the judge's.
#[test]
fn a_workers_attention_flag_is_kept() {
    let (store, _schema) = store("board_flagged_worker");
    let worker = ExecutionId::new("exec_flagged_worker").expect("valid execution");
    let mut opinion = Observation::basic(
        SemanticState::Waiting,
        Some(spawn_core::observation::WaitReason::WaitingForUserInput),
        SessionSeq(1),
        Confidence::new(0.5).expect("valid confidence"),
        "jev",
    );
    opinion.attention = true;
    let event = |source: Source, key: Option<&str>, kind: EventKind| NewEvent {
        agent_id: AgentId::new("agent_worker_flagged").expect("valid agent"),
        session_id: SessionId::new("session_flagged_worker").expect("valid session"),
        execution_id: Some(worker.clone()),
        source,
        source_event_id: key.map(str::to_string),
        kind,
    };
    store
        .append(event(Source::Bridge, Some("ws"), started()))
        .expect("the worker starts");
    store
        .append(event(
            Source::Observer,
            None,
            EventKind::ObservationRecorded {
                observation: opinion,
            },
        ))
        .expect("the worker's judgement");
    let row = store
        .fleet_board()
        .expect("the board reads")
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["session_id"] == "session_flagged_worker")
                .cloned()
        })
        .expect("the worker's row");
    assert_eq!(
        row["attention"], true,
        "a worker's flag is the judge's: {row}"
    );
}
