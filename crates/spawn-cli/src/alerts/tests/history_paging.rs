#![cfg(test)]
use super::super::Monitor;
use super::settings;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

const HOUR: i64 = 3_600_000;

pub(super) fn in_schema(name: &str, case: impl FnOnce(&PostgresStore, &mut postgres::Client)) {
    let schema = spawn_postgres::testing::TestSchema::new(name);
    let store = schema.store();
    let mut client = spawn_postgres::testing::common::admin(&schema);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case(&store, &mut client);
    }));
    drop(client);
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

pub(super) fn record(
    client: &mut postgres::Client,
    hours: i64,
    rec: &Value,
    same_xid: bool,
) -> (i64, i64) {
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
            &[&rec, &(hours * HOUR), &same_xid],
        )
        .expect("control record");
    (row.get(0), row.get(1))
}

#[test]
fn startup_history_replay_pages_past_first_slice_contract() {
    in_schema("alerts_hist_page", |store, client| {
        for i in 1..=5_i64 {
            record(
                client,
                6 - i,
                &json!({
                    "type": "backup.drilled.controllers",
                    "ok": i == 5,
                    "controller": "spawn",
                    "reason": if i == 5 { "ok" } else { "fail" },
                    "failure_category": "missing_commit"
                }),
                i == 3,
            );
        }
        let mut m = Monitor::with(settings());
        let mut lines = Vec::new();
        m.start_with_history_page(store, &mut lines, 2).unwrap();
        let rows = store.alert_rows().unwrap();
        assert!(
            rows["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["state"] != "open"),
            "paged replay must reach the final green drill: {rows}"
        );
    });
}
