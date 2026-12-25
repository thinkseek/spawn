// Terminal-event -> push enqueue/dedupe against a disposable migrated schema.

use spawn_postgres::testing::TestSchema;
use spawn_postgres::testing::common::admin;

use crate::serve::push_events::enqueue_new_events;
use spawn_postgres::PostgresStore;

fn setup() -> (TestSchema, PostgresStore, postgres::Client) {
    let schema = TestSchema::new("push_enqueue");
    let store = schema.store();
    let db = admin(schema.name());
    store
        .push_human("set_enabled", &serde_json::json!({"owner": "local_owner", "enabled": true}))
        .unwrap();
    store
        .push_human(
            "register",
            &serde_json::json!({
                "owner": "local_owner", "endpoint": "https://push.example/a",
                "keys": {"p256dh": "A".repeat(87), "auth": "B".repeat(22)}
            }),
        )
        .unwrap();
    (schema, store, db)
}

fn insert_event(client: &mut postgres::Client, seq: i64, kind: &serde_json::Value) {
    client
        .execute(
            "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
             values ('agent_control', 'session_control', 'control', $1, $2, $3)",
            &[kind, &seq, &(1_700_000_000_000_i64 + seq)],
        )
        .expect("insert event");
}

#[test]
fn task_event_enqueues_one_card_and_is_idempotent() {
    let (_schema, store, mut db) = setup();
    insert_event(
        &mut db, 1,
        &serde_json::json!({"name":"control.recorded","detail":{"record":{"type":"task.landed","id":12}}}),
    );
    let mut cursor = 0;
    assert_eq!(enqueue_new_events(&store, &store, &mut cursor), 1);
    assert_eq!(cursor, 1);
    assert_eq!(
        db.query_one("select count(*) from spawn_push_deliveries", &[])
            .unwrap().get::<_, i64>(0),
        1
    );
    let payload: serde_json::Value = db
        .query_one("select payload from spawn_push_deliveries limit 1", &[])
        .unwrap().get(0);
    assert_eq!(payload["status"], "delivered");
    assert!(payload["link"].as_str().unwrap().contains("task=12"));
    assert_eq!(enqueue_new_events(&store, &store, &mut cursor), 0);
    assert_eq!(store.push_enqueue_event(1, "control.recorded", "evt:1", &payload).unwrap(), 0);
}

#[test]
fn repeated_observations_dedupe_by_fingerprint() {
    let (_schema, store, mut db) = setup();
    let obs = serde_json::json!({"name":"observation.recorded","detail":{"observation":{
        "attention": true, "attention_reason": "permission", "fingerprint": "fp1"}}});
    insert_event(&mut db, 1, &obs);
    insert_event(&mut db, 2, &obs);
    let mut cursor = 0;
    assert_eq!(enqueue_new_events(&store, &store, &mut cursor), 2);
    assert_eq!(
        db.query_one(
            "select count(*) from spawn_push_deliveries where dedupe_key like 'obs:%'",
            &[]
        ).unwrap().get::<_, i64>(0),
        1
    );
}
