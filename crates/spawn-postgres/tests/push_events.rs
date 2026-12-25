mod common;

use serde_json::json;

use common::store;

#[test]
fn claim_stays_pending_while_push_is_disabled_and_resumes_when_reenabled() {
    let (store, _schema) = store("push_claim_opt_out");
    let owner = "local_owner";
    store
        .push_human("set_enabled", &json!({"owner": owner, "enabled": true}))
        .expect("enable push");
    store
        .push_human(
            "register",
            &json!({
                "owner": owner,
                "endpoint": "https://push.example/opt-out",
                "keys": {"p256dh": "A".repeat(87), "auth": "B".repeat(22)}
            }),
        )
        .expect("register subscription");

    let enqueued = store
        .push_enqueue_event(
            42,
            "control.recorded",
            "evt:42",
            &json!({"title": "decision"}),
        )
        .expect("enqueue while enabled");
    assert_eq!(enqueued, 1);

    store
        .push_human("set_enabled", &json!({"owner": owner, "enabled": false}))
        .expect("disable push");
    assert!(
        store
            .push_claim(20)
            .expect("claim while disabled")
            .is_empty(),
        "a pending delivery must not be claimed after the owner opts out"
    );

    store
        .push_human("set_enabled", &json!({"owner": owner, "enabled": true}))
        .expect("re-enable push");
    let claims = store.push_claim(20).expect("claim after re-enabling");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].endpoint, "https://push.example/opt-out");
    assert_eq!(claims[0].payload["title"], "decision");
}
