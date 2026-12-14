#![cfg(test)]
use super::super::Monitor;
use super::history_paging::{in_schema, record};
use super::settings;
use serde_json::json;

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
            false,
        )
        .0;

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
            false,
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
