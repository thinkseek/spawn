//! Startup history replay pages past the first slice (issue #526).
//!
//! A single `HISTORY` read stops at its limit, oldest first. When more
//! alert-family control records fall inside the 7-day window than one page
//! holds, the rows after that page — the newest failures and passes, including
//! the `backup.drilled.*` records that seed `drilled_pass_run` — used to be
//! dropped, and `start` then advanced `control_after` to the mirror clock so
//! no later tick fetched them either. The replay now keyset-pages
//! `(commit_xid, id)` inside the one mirror snapshot until a short page.

#![cfg(test)]

use super::super::Monitor;
use super::super::operations::DrillScope;
use super::settings;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

const HOUR: i64 = 3_600_000;

/// Run `case` on a migrated schema of its own, with an owner connection.
fn in_schema(name: &str, case: impl FnOnce(&PostgresStore, &mut postgres::Client)) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new(name);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let mut client =
        postgres::Client::connect(&owner, postgres::NoTls).expect("the owner connects");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case(&store, &mut client);
    }));
    drop(client);
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A control record `hours` before now. `same_xid` appends it inside the
/// previous insert's transaction so two rows share a `commit_xid` and the
/// keyset has to order on `id` as well.
fn record(client: &mut postgres::Client, hours: i64, record: &str, same_xid: bool) -> (i64, i64) {
    let record: Value = serde_json::from_str(record).expect("a record");
    let row = client
        .query_one(
            "with ins as (
                 insert into spawn_events (agent_id, session_id, execution_id, source,
                                            source_event_id, kind, session_seq, recorded_at_ms,
                                            commit_xid)
                 select 'agent_control', 'session_control', null, 'control', null,
                        jsonb_build_object('name', 'control.recorded',
                                           'detail', jsonb_build_object('record', $1::jsonb)),
                        coalesce((select max(session_seq) from spawn_events
                                   where session_id = 'session_control'), 0) + 1,
                        spawn_now_ms() - $2::bigint,
                        case when $3::bool
                             then (select commit_xid from spawn_events
                                    order by id desc limit 1)
                             else pg_current_xact_id() end
                 returning id, commit_xid
             )
             select id, commit_xid::text::bigint from ins",
            &[&record, &(hours * HOUR), &same_xid],
        )
        .expect("a control record");
    (row.get(0), row.get(1))
}

fn alert(client: &mut postgres::Client, key: &str) -> (String, Option<i64>) {
    client
        .query_opt(
            "select state, (cleared_evidence ->> 'event_id')::bigint
                       from spawn_alerts where key = $1",
            &[&key],
        )
        .expect("the alert reads")
        .map_or(("none".to_string(), None), |row| (row.get(0), row.get(1)))
}

fn filler(n: i64) -> String {
    json!({
        "type": "host.judge",
        "judgement": "right",
        "session_id": format!("session_page_{n}"),
        "execution_id": format!("exec_page_{n}"),
    })
    .to_string()
}

fn drilled(controller: &str, ok: bool, run: i64) -> String {
    json!({
        "type": "backup.drilled.controllers",
        "ok": ok,
        "reason": if ok { String::new() } else { format!("{controller}: tree differs") },
        "bundle": format!("b-{controller}-{run}"),
        "bundle_event_id": run,
        "mismatches": i64::from(!ok),
        "duration_ms": 100,
        "run": run,
        "controller": controller,
        "missions": [1],
        "source": "/data01/tmp/drill-page/alpha.git",
        "failure_category": if ok { Value::Null } else { json!("tree_mismatch") },
    })
    .to_string()
}

fn event_ids(page: &Value) -> Vec<i64> {
    page.as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["event_id"].as_i64().unwrap())
        .collect()
}

/// The three fillers ahead of the halt, so one `commit_xid` straddles the page
/// boundary at page size 2. Returns `(first, tie_first, tie_second)`: `first`
/// and `tie_first` are page 1, and `tie_second` shares `tie_first`'s xid as the
/// first row of page 2.
fn rows_before_the_boundary(client: &mut postgres::Client) -> [(i64, i64); 3] {
    let first = record(client, 2, &filler(1), false);
    let tie_first = record(client, 2, &filler(2), false);
    assert!(
        tie_first.1 > first.1,
        "page 1's two rows are different xids"
    );
    assert!(tie_first.0 > first.0);
    let tie_second = record(client, 2, &filler(3), true);
    assert_eq!(
        tie_second.1, tie_first.1,
        "the shared commit_xid straddles the page boundary"
    );
    assert!(tie_second.0 > tie_first.0, "the shared xid still grows id");
    [first, tie_first, tie_second]
}

/// More alert-family history than one page. The rows a truncated first page
/// would drop — a `mission.halted`, a `backup.drilled.controllers` failure and
/// the newer pass that clears it and seeds `drilled_pass_run` — sit on later
/// pages. One `commit_xid` straddles the page boundary, so the keyset is
/// `(xid, id)` and not `xid` alone. The page size is an argument of
/// `start_with_history_page` (2), never an environment variable.
#[test]
fn startup_history_replay_pages_past_the_first_slice() {
    in_schema("hist_page", |store, client| {
        // Page size 2. Six alert-family rows means three pages.
        let [first, tie_first, tie_second] = rows_before_the_boundary(client);
        // A halt fires only for a mission the mirror already folded. Adding the
        // mission is not an alert-family record, so it takes no history slot;
        // the halt itself is the fourth alert-family row.
        client
            .batch_execute(
                "select spawn_control_record('{\"type\":\"mission.added\",\"id\":7,\
                 \"text\":\"paged\",\"origin\":\"human\"}'::jsonb)",
            )
            .expect("mission 7");
        let halted = record(
            client,
            1,
            r#"{"type":"mission.halted","id":7,"reason":"paged halt"}"#,
            false,
        )
        .0;
        let failed = record(client, 1, &drilled("alpha", false, 2_000), false).0;
        let passed = record(client, 0, &drilled("alpha", true, 3_000), false).0;
        assert!(
            halted > tie_second.0 && failed > halted && passed > failed,
            "the rows a first page of 2 would drop are the newer event ids"
        );

        // The unpaged read of limit 2 is exactly page 1: `first` and
        // `tie_first`, stopping before the row that shares `tie_first`'s xid.
        let oldest = store.alert_history(0, 2).expect("the first slice");
        assert_eq!(event_ids(&oldest), vec![first.0, tie_first.0]);

        let page = store
            .alert_history_page(0, 2, None, &tie_first.1.to_string(), tie_first.0)
            .expect("the second page");
        assert_eq!(
            event_ids(&page),
            vec![tie_second.0, halted],
            "the keyset splits one commit_xid across the page boundary"
        );

        let mut lines = Vec::new();
        let mut monitor = Monitor::with(settings());
        monitor
            .start_with_history_page(store, &mut lines, 2)
            .expect("startup pages the whole window");

        let halt_key = format!("mission_halted:7:{halted}");
        assert_eq!(
            alert(client, &halt_key).0,
            "open",
            "the halt past the first page still fires: {lines:?}"
        );
        let drill_key = format!("drill_failed:{failed}");
        assert_eq!(
            alert(client, &drill_key),
            ("cleared".to_string(), Some(passed)),
            "the newer drilled pass, past the first page, clears the failure it follows"
        );
        assert_eq!(
            monitor
                .drilled_pass_run
                .get(&DrillScope::Controller("alpha".to_string())),
            Some(&3_000),
            "the pass past the first page seeds drilled_pass_run"
        );
        assert_eq!(
            monitor
                .drilled_pass_run
                .get(&DrillScope::ControllersRun)
                .copied(),
            Some(3_000),
            "a named controller pass also seeds the controllers-run watermark"
        );

        // A stale older failure recorded after the seeded pass must not fire:
        // the watermark came from the paged replay, not from the first slice.
        let stale = record(client, 0, &drilled("alpha", false, 1_000), false).0;
        monitor.check(store).expect("the next tick");
        assert_eq!(
            alert(client, &format!("drill_failed:{stale}")).0,
            "none",
            "drilled_pass_run from the later page suppresses the stale failure"
        );
    });
}
