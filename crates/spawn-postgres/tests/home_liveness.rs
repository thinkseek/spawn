//! The lean Home liveness read (`PostgresStore::home_liveness_24h`) must
//! answer exactly what `fleet_health`'s `generated_at_ms` and
//! `ladder_24h.liveness` answer, over the same half-open 24 h window and the
//! same principals `spawn_decisions` maps to `liveness` (`spawn-liveness` and
//! the bare `liveness` its `else` branch yields). A fixed `spawn_now_ms` in
//! the case's own schema makes the boundary rows deterministic and lets the
//! two reads be compared as one tuple.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`).

use postgres::Client;
use serde_json::Value;
use spawn_postgres::{PostgresStore, role_url_with_passfile};

mod common;
use common::{admin, schema_url, store};

/// A fixed database clock for the whole case: the boundary offsets below are
/// exact against it, and both reads see the same instant.
const NOW_MS: i64 = 1_900_000_000_000;
const DAY_MS: i64 = 86_400_000;

/// Freeze this schema's `spawn_now_ms` at [`NOW_MS`]. The store and the
/// reader resolve the unqualified name in this schema first.
fn freeze_clock(client: &mut Client) {
    client
        .batch_execute(&format!(
            "create or replace function spawn_now_ms() returns bigint \
             language sql immutable as $$ select {NOW_MS}::bigint $$"
        ))
        .expect("freeze the clock");
}

/// Insert one command at an explicit time; `key` keeps the unique
/// `(principal, idempotency_key)` pair distinct.
fn insert_command(client: &mut Client, principal: &str, at_ms: i64, key: &str) {
    client
        .execute(
            "insert into spawn_commands
                (principal, idempotency_key, agent_id, session_id, action, created_at_ms)
             values ($1, $2, 'agent_liveness', 'session_liveness', '{}'::jsonb, $3)",
            &[&principal, &key, &at_ms],
        )
        .expect("insert the command");
}

/// The liveness count `fleet_health` reports for the same frozen clock.
fn health_liveness(store: &PostgresStore) -> (i64, i64) {
    let health: Value = store.fleet_health().expect("the fleet health reads");
    let now = health["generated_at_ms"].as_i64().expect("generated_at_ms");
    let liveness = health["ladder_24h"]["liveness"]
        .as_i64()
        .expect("ladder_24h.liveness");
    (now, liveness)
}

#[test]
fn empty_schema_reports_the_clock_and_zero_restarts_like_fleet_health() {
    let (store, schema) = store("home_liveness_empty");
    freeze_clock(&mut admin(&schema));

    assert_eq!(
        store.home_liveness_24h().expect("the lean read"),
        (NOW_MS, 0)
    );
    assert_eq!(health_liveness(&store), (NOW_MS, 0));
}

#[test]
fn counts_only_liveness_in_the_half_open_window_like_fleet_health() {
    let (store, schema) = store("home_liveness_window");
    let mut owner = admin(&schema);
    freeze_clock(&mut owner);

    // The four boundary points of `[NOW - 24h, NOW)` for the liveness tier.
    insert_command(&mut owner, "spawn-liveness", NOW_MS - DAY_MS - 1, "before");
    insert_command(&mut owner, "spawn-liveness", NOW_MS - DAY_MS, "at-lower");
    insert_command(&mut owner, "spawn-liveness", NOW_MS - 1, "before-now");
    insert_command(&mut owner, "spawn-liveness", NOW_MS, "at-now");
    // Other principals inside the window: none is the liveness restart count.
    for (principal, key) in [
        ("spawn-dispatch", "dispatch"),
        ("spawn_supervisor", "supervisor"),
        ("human", "human"),
        ("spawn", "spawn"),
    ] {
        insert_command(&mut owner, principal, NOW_MS - 1_000, key);
    }
    drop(owner);

    // Exactly the lower bound and the row one ms before `now` count: 2.
    let expected = (NOW_MS, 2);
    assert_eq!(store.home_liveness_24h().expect("the lean read"), expected);
    assert_eq!(health_liveness(&store), expected);

    // The read-only login `spawn serve` uses has SELECT on `spawn_commands`
    // (grant select on all tables) and must get the identical pair.
    let reader_url =
        role_url_with_passfile(&schema_url(&schema), "spawn_reader", None).expect("reader url");
    let reader_store = PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the reader store connects");
    assert_eq!(
        reader_store.home_liveness_24h().expect("the reader read"),
        expected
    );
}

#[test]
fn counts_bare_liveness_principal_identically_to_fleet_health() {
    let (store, schema) = store("home_liveness_bare_principal");
    let mut owner = admin(&schema);
    freeze_clock(&mut owner);

    // `spawn_decisions` maps the bare principal `liveness` to tier
    // `liveness` through its `else c.principal` fall-through (reachable via
    // `spawn submit --principal liveness`), exactly like the explicit
    // `when 'spawn-liveness'`. The bare rows below span the window boundary:
    // one before the lower bound and one exactly at `now` are outside; the
    // lower-bound row and the row one ms before `now` are inside.
    insert_command(&mut owner, "liveness", NOW_MS - DAY_MS - 1, "bare-before");
    insert_command(&mut owner, "liveness", NOW_MS - DAY_MS, "bare-at-lower");
    insert_command(&mut owner, "liveness", NOW_MS - 1, "bare-before-now");
    insert_command(&mut owner, "liveness", NOW_MS, "bare-at-now");
    // The hyphenated spelling is counted too; the two spellings sum.
    insert_command(
        &mut owner,
        "spawn-liveness",
        NOW_MS - 1_000,
        "hyphen-inside",
    );
    drop(owner);

    // Two bare rows inside `[NOW - 24h, NOW)` plus the one hyphenated row.
    let expected = (NOW_MS, 3);
    let home = store.home_liveness_24h().expect("the lean read");
    let fleet = health_liveness(&store);
    assert_eq!(home, expected);
    assert_eq!(fleet, expected);
    // The lean read and the full fleet read report the identical tuple.
    assert_eq!(home, fleet);
}
