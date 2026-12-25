// Terminal event -> enqueue -> claim -> fake Web Push transport integration.

use std::sync::Mutex;

use spawn_postgres::testing::TestSchema;
use spawn_postgres::testing::common::admin;

use crate::serve::push_events::enqueue_new_events;
use crate::serve::push_transport::{deliver_pending, PushRequest, PushTransport, SendStatus};
use spawn_postgres::PostgresStore;

struct FakeTransport {
    seen: Mutex<Vec<(String, serde_json::Value)>>,
    outcome: SendStatus,
}

impl PushTransport for FakeTransport {
    fn send(&self, request: &PushRequest) -> Result<SendStatus, String> {
        self.seen
            .lock()
            .unwrap()
            .push((request.endpoint.clone(), request.payload.clone()));
        Ok(self.outcome)
    }
}

fn setup() -> (TestSchema, PostgresStore, postgres::Client) {
    let schema = TestSchema::new("push_delivery");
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
fn delivered_event_is_sent_once_and_marked_sent() {
    let (_schema, store, mut db) = setup();
    insert_event(
        &mut db, 1,
        &serde_json::json!({"name":"control.recorded","detail":{"record":{"type":"task.landed","id":12}}}),
    );
    let mut cursor = 0;
    assert_eq!(enqueue_new_events(&store, &store, &mut cursor), 1);
    let transport = FakeTransport { seen: Mutex::new(Vec::new()), outcome: SendStatus::Delivered };
    assert_eq!(deliver_pending(&store, &transport), 1);
    let seen = transport.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "https://push.example/a");
    assert_eq!(seen[0].1["status"], "delivered");
    assert!(seen[0].1["title"].as_str().unwrap().contains("12"));
    assert_eq!(
        db.query_one("select status from spawn_push_deliveries", &[])
            .unwrap().get::<_, String>(0),
        "sent"
    );
}

#[test]
fn gone_response_removes_dead_subscription_and_cascades() {
    let (_schema, store, mut db) = setup();
    store
        .push_human("unregister", &serde_json::json!({"owner": "local_owner", "endpoint": "https://push.example/a"}))
        .unwrap();
    store
        .push_human(
            "register",
            &serde_json::json!({
                "owner": "local_owner", "endpoint": "https://push.example/b",
                "keys": {"p256dh": "C".repeat(87), "auth": "D".repeat(22)}
            }),
        )
        .unwrap();
    insert_event(
        &mut db, 1,
        &serde_json::json!({"name":"control.recorded","detail":{"record":{"type":"task.aborted","id":13}}}),
    );
    let mut cursor = 0;
    enqueue_new_events(&store, &store, &mut cursor);
    let gone = FakeTransport { seen: Mutex::new(Vec::new()), outcome: SendStatus::Gone };
    assert_eq!(deliver_pending(&store, &gone), 0);
    assert_eq!(
        db.query_one("select count(*) from spawn_push_subscriptions", &[])
            .unwrap().get::<_, i64>(0),
        0
    );
    assert_eq!(
        db.query_one("select count(*) from spawn_push_deliveries", &[])
            .unwrap().get::<_, i64>(0),
        0
    );
}
