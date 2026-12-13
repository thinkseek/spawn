//! Goal 3 of `thinkseek/spawn#379`: per-session cold-start fold snapshots
//! in PostgreSQL.
//!
//! Requires a real database (`SPAWN_TEST_DATABASE_URL`, PG16 in the gate):
//! every case runs in a schema of its own and tests do not skip.
//!
//! Covers the three contracts from the issue:
//! a) a cold start with a persisted snapshot plus the tail reaches the exact
//!    same [`spawn_core::bridge::Bridge::fold_fingerprint`] as a cold start
//!    folding the whole session ledger from event 0, through the real
//!    `spawn_session_fold_snapshots` table and the real `PostgresStore`
//!    adapter;
//! b) a corrupt payload or a version-mismatched row falls back to the full
//!    replay and the recovery flush heals the row;
//! c) concurrent and idempotent upserts never lose a row or regress
//!    `last_event_id` (the compare-and-set upsert).

use std::sync::Arc;
use std::sync::Barrier;
use std::thread;

use postgres::Client;
use spawn_core::bridge::Bridge;
use spawn_core::bridge::BridgeConfig;
use spawn_core::event::{CommandStep, EndCause, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{EventLog, SessionFoldSnapshotStore};
use spawn_core::screen::ScreenState;
use spawn_core::time::SystemClock;
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, store, url};

const SESSION: &str = "session_379_pg";
const AGENT: &str = "agent_379_pg";
const EXECUTION: &str = "exec_379_pg_1";
const WORKSPACE: &str = "local:/tmp/iss-379-pg-fold-ws";

/// Concurrency fan-out for the upsert race.
const RACE_THREADS: usize = 8;
/// Highest watermark the concurrent upserts write.
const RACE_MAX_WM: u64 = 160;

fn config() -> BridgeConfig {
    let mut config = BridgeConfig::new("fold-379-pg-test");
    config.recover_worker_leases = false;
    config
}

/// A Bridge over the real PG log/queue/snapshot store and an in-memory
/// workspace/terminal fake (the fold only calls `canonical`, which has an
/// identity default).
fn bridge(store: &Arc<PostgresStore>, snapshots: bool) -> Bridge {
    let host = Arc::new(MemoryStore::new("fold-379-pg", Arc::new(SystemClock)));
    let bridge = Bridge::new(store.clone(), store.clone(), host.clone(), host, config());
    if snapshots {
        bridge.with_fold_snapshot_store(store.clone())
    } else {
        bridge
    }
}

fn push(store: &PostgresStore, kind: EventKind) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(AGENT).expect("agent id"),
            session_id: SessionId::new(SESSION).expect("session id"),
            execution_id: Some(ExecutionId::new(EXECUTION).expect("execution id")),
            source: Source::Bridge,
            source_event_id: None,
            kind,
        })
        .expect("append event");
}

/// The prefix through a live mid-turn execution (seven events).
fn seed_prefix(store: &PostgresStore) {
    push(
        store,
        EventKind::ExecutionStarted {
            engine: spawn_core::driver::DEFAULT.to_string(),
            workspace: WorkspaceId::new(WORKSPACE).expect("workspace id"),
            command_id: CommandId(1),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: Some(128),
            launch: None,
        },
    );
    push(
        store,
        EventKind::CommandAccepted {
            command_id: CommandId(1),
        },
    );
    push(
        store,
        EventKind::CommandStepped {
            command_id: CommandId(1),
            step: CommandStep::Mounted,
            workspace: Some(WorkspaceId::new(WORKSPACE).expect("workspace id")),
        },
    );
    push(
        store,
        EventKind::CommandStepped {
            command_id: CommandId(1),
            step: CommandStep::Typed,
            workspace: None,
        },
    );
    push(store, EventKind::MessageReceived {});
    push(
        store,
        EventKind::ScreenObserved {
            state: ScreenState::Ready,
            evidence: "prompt ready".to_string(),
        },
    );
    push(
        store,
        EventKind::TurnStopped {
            input_tokens: Some(11),
            output_tokens: Some(22),
        },
    );
}

/// The five tail events after the snapshot point.
fn append_tail(store: &PostgresStore) {
    push(
        store,
        EventKind::CommandStepped {
            command_id: CommandId(1),
            step: CommandStep::Pressed,
            workspace: None,
        },
    );
    push(
        store,
        EventKind::ScreenObserved {
            state: ScreenState::Busy,
            evidence: "turn running".to_string(),
        },
    );
    push(
        store,
        EventKind::TurnStopped {
            input_tokens: Some(3),
            output_tokens: Some(4),
        },
    );
    push(
        store,
        EventKind::ExecutionEnded {
            cause: EndCause::Exited,
            exit_code: Some(0),
            signal: None,
            evidence: None,
        },
    );
    push(
        store,
        EventKind::CommandFinished {
            command_id: CommandId(1),
            succeeded: true,
            error: None,
        },
    );
}

fn session_max_event_id(client: &mut Client) -> i64 {
    client
        .query_one(
            "select coalesce(max(id), 0) from spawn_events where session_id = $1",
            &[&SESSION],
        )
        .expect("max event id")
        .get(0)
}

fn snapshot_row(client: &mut Client) -> (i32, i64, Vec<u8>) {
    client
        .query_one(
            "select fold_version, last_event_id, payload \
               from spawn_session_fold_snapshots where session_id = $1",
            &[&SESSION],
        )
        .map(|row| (row.get(0), row.get(1), row.get::<_, Vec<u8>>(2)))
        .expect("the snapshot row")
}

/// Create the schema, seed the prefix and let a snapshot-enabled Bridge
/// persist the first snapshot. Returns the shared store, the schema name and
/// the schema guard (the caller must keep the guard alive for the test).
fn prefix_snapshot(case: &str) -> (Arc<PostgresStore>, String, common::Schema) {
    let (store, schema) = store(case);
    let schema_name = schema.name().to_string();
    let store = Arc::new(store);
    seed_prefix(&store);
    let mut first = bridge(&store, true);
    first
        .recover()
        .expect("prefix recovery with snapshot flush");
    let mut client = admin(&schema_name);
    let (version, watermark, payload) = snapshot_row(&mut client);
    assert_eq!(version, 1, "the first snapshot writes version 1");
    assert_eq!(watermark, session_max_event_id(&mut client));
    assert!(
        payload.starts_with(b"spawn-session-fold-snapshot 1 "),
        "the payload is the versioned envelope"
    );
    (store, schema_name, schema)
}

#[test]
fn pg_snapshot_plus_tail_matches_full_replay() {
    let (store, schema_name, _schema) = prefix_snapshot("fold_e2e");
    append_tail(&store);
    let tail_watermark = {
        let mut client = admin(&schema_name);
        session_max_event_id(&mut client)
    };

    // Oracle: a cold Bridge with no snapshot store folds all 12 events.
    let mut full = bridge(&store, false);
    full.recover().expect("full recovery");
    let full_fingerprint = full.fold_fingerprint();

    // Snapshot path over real PG: load the row, replay only the tail.
    let mut resumed = bridge(&store, true);
    resumed.recover().expect("snapshot recovery");
    assert_eq!(
        resumed.fold_fingerprint(),
        full_fingerprint,
        "PG snapshot + tail must equal the event-0 fold exactly"
    );

    // The recovery refreshed the row at the tail watermark.
    let mut client = admin(&schema_name);
    let (version, watermark, _payload) = snapshot_row(&mut client);
    assert_eq!(version, 1);
    assert_eq!(watermark, tail_watermark);
}

#[test]
fn pg_corrupt_snapshot_falls_back_and_heals() {
    let (store, schema_name, _schema) = prefix_snapshot("fold_corrupt"); // No tail: replay must heal even at the same watermark.

    let mut full = bridge(&store, false);
    full.recover().expect("full recovery");
    let full_fingerprint = full.fold_fingerprint();

    // Corrupt the persisted envelope bytes directly in PostgreSQL.
    {
        let mut client = admin(&schema_name);
        let updated = client
            .execute(
                "update spawn_session_fold_snapshots set payload = $1 where session_id = $2",
                &[&b"corrupt-envelope-bytes".as_slice(), &SESSION],
            )
            .expect("corrupt the payload");
        assert_eq!(updated, 1);
    }

    let mut resumed = bridge(&store, true);
    resumed.recover().expect("recovery over a corrupt snapshot");
    assert_eq!(
        resumed.fold_fingerprint(),
        full_fingerprint,
        "a corrupt PG snapshot must fall back to the full fold"
    );

    // The recovery flush healed the row.
    let mut client = admin(&schema_name);
    let (version, watermark, payload) = snapshot_row(&mut client);
    assert_eq!(version, 1);
    assert_eq!(watermark, session_max_event_id(&mut client));
    assert!(payload.starts_with(b"spawn-session-fold-snapshot 1 "));

    // A further cold start on the healed row agrees with the full fold.
    let mut again = bridge(&store, true);
    again.recover().expect("recovery on the healed snapshot");
    assert_eq!(again.fold_fingerprint(), full_fingerprint);
}

#[test]
fn pg_version_mismatch_falls_back_and_heals() {
    let (store, schema_name, _schema) = prefix_snapshot("fold_version");
    append_tail(&store);

    let mut full = bridge(&store, false);
    full.recover().expect("full recovery");
    let full_fingerprint = full.fold_fingerprint();

    // The row's version column names a format this build cannot read.
    {
        let mut client = admin(&schema_name);
        client
            .execute(
                "update spawn_session_fold_snapshots set fold_version = 999 where session_id = $1",
                &[&SESSION],
            )
            .expect("bump the version");
    }

    let mut resumed = bridge(&store, true);
    resumed
        .recover()
        .expect("recovery over a version-mismatched snapshot");
    assert_eq!(
        resumed.fold_fingerprint(),
        full_fingerprint,
        "a version-mismatched PG snapshot must fall back to the full fold"
    );

    let mut client = admin(&schema_name);
    let (version, _watermark, payload) = snapshot_row(&mut client);
    assert_eq!(version, 1, "the heal flush writes the current version");
    assert!(payload.starts_with(b"spawn-session-fold-snapshot 1 "));
}

#[test]
fn pg_only_a_format_change_can_replace_an_equal_watermark() {
    let (store, schema) = store("fold_same_watermark");
    let mut client = admin(&schema);
    let write = |last_event_id, fold_version, body: &[u8]| {
        store
            .upsert_fold_snapshot(&spawn_core::port::FoldSnapshotRow {
                session_id: SESSION.to_string(),
                fold_version,
                last_event_id,
                payload: body.to_vec(),
            })
            .expect("upsert");
    };
    write(5, 1, b"first");
    write(5, 1, b"duplicate");
    write(4, 2, b"stale");
    assert_eq!(snapshot_row(&mut client), (1, 5, b"first".to_vec()));
    write(5, 2, b"new format");
    assert_eq!(snapshot_row(&mut client), (2, 5, b"new format".to_vec()));
}

#[test]
fn pg_concurrent_and_idempotent_upserts_keep_the_max_watermark() {
    let (store, schema) = store("fold_race");
    let schema_name = schema.name().to_string();

    // Eight independent connections/stores, each owning its own client.
    let mut stores: Vec<PostgresStore> = vec![store];
    for _ in 0..7 {
        stores.push(
            PostgresStore::connect_in_schema_with_options(
                &url(),
                &schema_name,
                &spawn_postgres::ConnectOptions::default(),
            )
            .expect("an extra store connection"),
        );
    }

    let barrier = Arc::new(Barrier::new(RACE_THREADS));
    let mut handles = Vec::new();
    for (thread_index, store) in stores.into_iter().enumerate() {
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            // Strided watermarks so every thread writes a spread of values;
            // arrival order across threads is arbitrary.
            let mut wm = thread_index as u64 + 1;
            while wm <= RACE_MAX_WM {
                let payload = format!("payload-{wm}").into_bytes();
                store
                    .upsert_fold_snapshot(&spawn_core::port::FoldSnapshotRow {
                        session_id: "session_race".to_string(),
                        fold_version: 1,
                        last_event_id: wm,
                        payload,
                    })
                    .expect("concurrent upsert");
                wm += RACE_THREADS as u64;
            }
        }));
    }
    for handle in handles {
        handle.join().expect("the upsert thread must not panic");
    }

    let mut client = admin(&schema_name);
    let (stored_wm, payload): (i64, Vec<u8>) = client
        .query_one(
            "select last_event_id, payload \
               from spawn_session_fold_snapshots where session_id = 'session_race'",
            &[],
        )
        .map(|row| (row.get(0), row.get::<_, Vec<u8>>(1)))
        .expect("the race row");
    // The compare-and-set upsert leaves exactly the max watermark's fold.
    let max_wm_i64 = i64::try_from(RACE_MAX_WM).unwrap();
    assert_eq!(stored_wm, max_wm_i64, "the watermark never regresses");
    assert_eq!(payload, format!("payload-{RACE_MAX_WM}").into_bytes());

    // Idempotent repeated upserts of the same watermark keep one row.
    let main = PostgresStore::connect_in_schema_with_options(
        &url(),
        &schema_name,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the idempotency store");
    for _ in 0..5 {
        main.upsert_fold_snapshot(&spawn_core::port::FoldSnapshotRow {
            session_id: "session_race".to_string(),
            fold_version: 1,
            last_event_id: RACE_MAX_WM,
            payload: format!("payload-{RACE_MAX_WM}").into_bytes(),
        })
        .expect("idempotent upsert");
    }
    // A stale upsert after the max must be a no-op, not a regression.
    main.upsert_fold_snapshot(&spawn_core::port::FoldSnapshotRow {
        session_id: "session_race".to_string(),
        fold_version: 1,
        last_event_id: RACE_MAX_WM - 1,
        payload: b"stale".to_vec(),
    })
    .expect("stale upsert is accepted as a no-op");

    let count: i64 = client
        .query_one(
            "select count(*) from spawn_session_fold_snapshots where session_id = 'session_race'",
            &[],
        )
        .expect("count")
        .get(0);
    assert_eq!(count, 1);
    let (wm, payload): (i64, Vec<u8>) = client
        .query_one(
            "select last_event_id, payload from spawn_session_fold_snapshots \
              where session_id = 'session_race'",
            &[],
        )
        .map(|row| (row.get(0), row.get::<_, Vec<u8>>(1)))
        .expect("final row");
    assert_eq!(wm, max_wm_i64);
    assert_eq!(payload, format!("payload-{RACE_MAX_WM}").into_bytes());
}
