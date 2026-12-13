//! An input that waits for its session's turn (objective 015): the Bridge
//! records `command.step` `waiting` for it and leaves it unfinished.
//! `spawn_claim` then hands out what comes behind it (a `stop`, and a later
//! input so it can be recorded waiting too), while an unfinished command
//! with no `waiting` step still holds everything behind it. `spawn_release`
//! makes a held command claimable again after the given time, and only for
//! the lease that holds it. The `waiting` step is no activity: it moves
//! neither the dispatcher's latest evidence nor a session's latest fact.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use std::time::Duration;

use spawn_core::command::{CommandAction, Outcome, Submission};
use spawn_core::event::{CommandStep, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::{CommandQueue, EventLog};
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, store};

const SESSION: &str = "session_resident_waiting";
const AGENT: &str = "agent_resident_waiting";

fn submit(store: &PostgresStore, principal: &str, key: &str, action: CommandAction) -> CommandId {
    store
        .submit(
            &Principal::new(principal).expect("valid principal"),
            &Submission {
                agent_id: AgentId::new(AGENT).expect("valid agent"),
                session_id: SessionId::new(SESSION).expect("valid session"),
                idempotency_key: IdempotencyKey::new(key).expect("valid key"),
                action,
            },
        )
        .expect("submit")
}

fn input(text: &str) -> CommandAction {
    CommandAction::Input {
        text: text.to_string(),
        tags: Vec::new(),
    }
}

/// The Bridge's `waiting` step for `command`, under its key.
fn waiting(store: &PostgresStore, command: CommandId, source: Source) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(AGENT).expect("valid agent"),
            session_id: SessionId::new(SESSION).expect("valid session"),
            execution_id: None,
            source,
            source_event_id: Some(format!("cmd_{}:waiting", command.0)),
            kind: EventKind::CommandStepped {
                command_id: command,
                step: CommandStep::Waiting,
                workspace: None,
            },
        })
        .expect("append");
}

#[test]
fn a_stop_behind_a_waiting_input_is_handed_out_and_nothing_behind_an_input_not_waiting() {
    let (store, _schema) = store("waiting_claim");
    let ttl = Duration::from_mins(1);
    let first = submit(&store, "human", "note-1", input("first"));
    let second = submit(&store, "spawn_supervisor", "note-2", input("second"));
    let stop = submit(&store, "human", "stop-1", CommandAction::Stop {});

    let claimed = store.claim("w1", ttl).expect("claim").expect("the first");
    assert_eq!(claimed.command_id, first);
    assert_eq!(claimed.principal, "human");
    // Its lease is let go: it is claimable again once the wait is over.
    store.release(&claimed, Duration::ZERO).expect("release");
    let again = store
        .claim("w1", ttl)
        .expect("claim")
        .expect("the first again");
    assert_eq!(
        again.command_id, first,
        "nothing behind an input not waiting"
    );
    store
        .release(&again, Duration::from_mins(5))
        .expect("release");
    assert!(
        store.claim("w1", ttl).expect("claim").is_none(),
        "unfinished and not waiting: everything behind it waits, a stop too"
    );

    // Recorded waiting by the Bridge: what comes behind it is handed out,
    // the input behind it too, so it can be recorded waiting in its turn.
    waiting(&store, first, Source::Bridge);
    let next = store.claim("w1", ttl).expect("claim").expect("the second");
    assert_eq!(next.command_id, second);
    assert_eq!(next.principal, "spawn_supervisor");
    assert!(
        store.claim("w1", ttl).expect("claim").is_none(),
        "the second holds its lease and is not waiting: the stop waits"
    );
    waiting(&store, second, Source::Bridge);
    let handed = store.claim("w1", ttl).expect("claim").expect("the stop");
    assert_eq!(handed.command_id, stop);
    store.finish(&handed, &Outcome::Succeeded).expect("finish");
}

#[test]
fn only_the_bridges_waiting_step_lets_commands_pass() {
    let (store, _schema) = store("waiting_source");
    let ttl = Duration::from_mins(1);
    let first = submit(&store, "human", "note-1", input("first"));
    submit(&store, "human", "stop-1", CommandAction::Stop {});
    let claimed = store.claim("w1", ttl).expect("claim").expect("the first");
    store
        .release(&claimed, Duration::from_mins(5))
        .expect("release");
    waiting(&store, first, Source::Gateway);
    assert!(
        store.claim("w1", ttl).expect("claim").is_none(),
        "a waiting step is the Bridge's"
    );
}

#[test]
fn a_release_moves_only_the_lease_that_holds_the_command() {
    let (store, schema) = store("waiting_release");
    let first = submit(&store, "human", "note-1", input("first"));
    let stale = store
        .claim("w1", Duration::ZERO)
        .expect("claim")
        .expect("the first");
    // The lease ran out and another claim took it over.
    let current = store
        .claim("w2", Duration::from_mins(1))
        .expect("claim")
        .expect("taken over");
    assert_eq!(current.command_id, first);
    assert!(current.attempt > stale.attempt);
    let lease = |schema: &str| -> i64 {
        admin(schema)
            .query_one(
                "select lease_until_ms - spawn_now_ms() from spawn_commands where id = $1",
                &[&i64::try_from(first.0).expect("small")],
            )
            .expect("lease")
            .get(0)
    };
    let before = lease(&schema);
    store
        .release(&stale, Duration::ZERO)
        .expect("a stale release is no error");
    let after = lease(&schema);
    assert!(
        after > 30_000 && after <= before,
        "the stale attempt left the lease alone: {before} then {after}"
    );
    store.release(&current, Duration::ZERO).expect("release");
    assert!(lease(&schema) <= 0, "released at once");

    // A finished command is not revived by a release.
    let claimed = store
        .claim("w1", Duration::from_mins(1))
        .expect("claim")
        .expect("again");
    store.finish(&claimed, &Outcome::Succeeded).expect("finish");
    store.release(&claimed, Duration::ZERO).expect("release");
    assert!(
        store
            .claim("w1", Duration::from_mins(1))
            .expect("claim")
            .is_none()
    );
}

/// The dispatcher's `evidence_seq` (what a judgement must cover not to look
/// stale) does not move with a `waiting` step; another command step does.
#[test]
fn a_waiting_step_is_not_evidence_the_judgement_must_cover() {
    let (store, _schema) = store("waiting_evidence");
    store
        .append(NewEvent {
            agent_id: AgentId::new(AGENT).expect("valid agent"),
            session_id: SessionId::new(SESSION).expect("valid session"),
            execution_id: None,
            source: Source::Claude,
            source_event_id: Some("message-1".to_string()),
            kind: EventKind::MessageReceived {},
        })
        .expect("append");
    let evidence = || store.dispatch_facts().expect("facts")[0]["evidence_seq"].clone();
    let before = evidence();
    assert!(before.is_u64(), "{before}");
    waiting(&store, CommandId(1), Source::Bridge);
    assert_eq!(evidence(), before, "a waiting input is not activity");
    store
        .append(NewEvent {
            agent_id: AgentId::new(AGENT).expect("valid agent"),
            session_id: SessionId::new(SESSION).expect("valid session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("cmd_1:typing".to_string()),
            kind: EventKind::CommandStepped {
                command_id: CommandId(1),
                step: CommandStep::Typing,
                workspace: None,
            },
        })
        .expect("append");
    assert_ne!(evidence(), before, "the typing is");
}

#[test]
fn cancelled_and_non_human_failed_commands_keep_human_contract() {
    let (store, schema) = store("cancelled_states");
    let ttl = Duration::from_mins(1);
    let human_fail = submit(&store, "human", "h-fail", input("hi"));
    let loop_fail = submit(&store, "spawn-dispatch", "l-fail", input("continue"));
    let stale_nudge = submit(&store, "spawn-dispatch", "l-cont", input("continue"));

    let c1 = store.claim("w1", ttl).expect("claim").expect("human");
    assert!(c1.created_at_ms > 0);
    store
        .finish(&c1, &Outcome::Failed("no exec".into()))
        .expect("finish human");
    let c2 = store.claim("w1", ttl).expect("claim").expect("loop");
    store
        .finish(&c2, &Outcome::Failed("terminal gone".into()))
        .expect("finish loop");

    let open = store
        .open_continue_commands(SESSION)
        .expect("open continues");
    assert_eq!(open, vec![i64::try_from(stale_nudge.0).expect("id")]);
    assert!(
        store
            .cancel_open_command(open[0], "superseded")
            .expect("cancel"),
        "open continue cancelled"
    );
    assert!(
        store
            .open_continue_commands(SESSION)
            .expect("after")
            .is_empty()
    );

    let mut client = admin(&schema);
    let mut row_state = |id: CommandId| -> (String, Option<bool>) {
        let row = client
            .query_one(
                "select state, succeeded from spawn_commands where id = $1",
                &[&i64::try_from(id.0).expect("id")],
            )
            .expect("row");
        (row.get(0), row.get(1))
    };
    assert_eq!(row_state(human_fail), ("finished".into(), Some(false)));
    assert_eq!(row_state(loop_fail), ("failed".into(), Some(false)));
    assert_eq!(row_state(stale_nudge), ("cancelled".into(), None));

    let failed = store.alert_failed_commands(0).expect("alert failed");
    let keys: Vec<&str> = failed
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|v| v["key"].as_str())
        .collect();
    assert!(keys.contains(&"h-fail") && keys.contains(&"l-fail"));
    assert!(!keys.contains(&"l-cont"));
}
