#![cfg(test)]
use super::super::Monitor;
use super::settings;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

const HOUR: i64 = 3_600_000;

fn in_schema(name: &str, case: impl FnOnce(&PostgresStore, &mut postgres::Client)) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
    let schema = spawn_postgres::testing::TestSchema::new(name);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("migrated schema");
    let sep = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{sep}options=-csearch_path%3D{schema}");
    let mut client = postgres::Client::connect(&owner, postgres::NoTls).expect("owner connects");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case(&store, &mut client);
    }));
    drop(client);
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn record(client: &mut postgres::Client, hours: i64, rec: &Value) -> i64 {
    client
        .query_one(
            "insert into spawn_events (agent_id, session_id, execution_id, source,
                                       source_event_id, kind, session_seq, recorded_at_ms)
             select 'agent_control', 'session_control', null, 'control', null,
                    jsonb_build_object('name', 'control.recorded',
                                       'detail', jsonb_build_object('record', $1::jsonb)),
                    coalesce((select max(session_seq) from spawn_events
                               where session_id = 'session_control'), 0) + 1,
                    spawn_now_ms() - $2::bigint
             returning id",
            &[&rec, &(hours * HOUR)],
        )
        .expect("control record")
        .get(0)
}

#[test]
fn monitor_restart_rebuilds_open_alerts_and_clears_on_recovery_contract() {
    in_schema("alerts_restart_s36b", |store, client| {
        let source = "/live/missions/spawn.git";
        let commit = "a".repeat(40);
        let req_id = record(
            client,
            2,
            &json!({
                "type": "source.push_requested",
                "source": source,
                "commit": commit,
                "ref": format!("refs/spawn-owner/{commit}")
            }),
        );

        let mut m1 = Monitor::with(settings());
        m1.check(store).unwrap();
        assert_eq!(
            store
                .open_alert_rows_of(&["owner_request_waiting"])
                .unwrap()
                .len(),
            1
        );

        let mut m2 = Monitor::with(settings());
        m2.check(store).unwrap();
        assert_eq!(
            store
                .open_alert_rows_of(&["owner_request_waiting"])
                .unwrap()
                .len(),
            1
        );

        record(
            client,
            0,
            &json!({
                "type": "source.moved",
                "source": source,
                "from": "0".repeat(40),
                "to": commit,
                "request": req_id,
                "by": "human"
            }),
        );
        let mut m3 = Monitor::with(settings());
        m3.check(store).unwrap();
        assert!(
            store
                .open_alert_rows_of(&["owner_request_waiting"])
                .unwrap()
                .is_empty()
        );
    });
}
