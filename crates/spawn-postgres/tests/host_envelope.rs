//! `spawn_host_record` validation for `host.envelope`, `admission.waiting`, and `admission.admitted` (objective 029).

use serde_json::json;
use spawn_postgres::testing::TestDatabase;

#[test]
fn host_envelope_records_validate_and_read_latest() {
    let db = TestDatabase::new("host_envelope_029");
    let store = db.store();

    assert_eq!(store.host_envelope().unwrap(), json!(null));
    for bad in [
        json!({"type": "host.envelope", "state": "bogus"}),
        json!({"type": "host.envelope", "state": "systemd", "slice": "spawn.slice"}),
        json!({"type": "host.envelope", "state": "unavailable"}),
    ] {
        assert!(store.host_record(&bad).is_err(), "expected refusal: {bad}");
    }

    store
        .host_record(&json!({"type": "host.envelope", "state": "off"}))
        .unwrap();
    assert_eq!(store.host_envelope().unwrap()["state"], "off");

    store
        .host_record(&json!({
            "type": "host.envelope",
            "state": "unavailable",
            "error": "no user manager"
        }))
        .unwrap();
    assert_eq!(store.host_envelope().unwrap()["state"], "unavailable");

    store
        .host_record(&json!({
            "type": "host.envelope",
            "state": "systemd",
            "slice": "spawn.slice",
            "memory_high": 17_179_869_184_u64,
            "memory_max": 21_474_836_480_u64,
            "cpu_weight": 50,
            "execution_memory_high": 10_737_418_240_u64,
            "execution_memory_max": 12_884_901_888_u64,
            "execution_memory_swap_max": 4_294_967_296_u64,
            "gate_memory_high": 10_737_418_240_u64,
            "gate_memory_max": 12_884_901_888_u64,
            "gate_memory_swap_max": 4_294_967_296_u64,
        }))
        .unwrap();
    let latest = store.host_envelope().unwrap();
    assert_eq!(latest["state"], "systemd");
    assert_eq!(latest["slice"], "spawn.slice");
}

#[test]
fn admission_records_validate_and_track_open_waits() {
    let db = TestDatabase::new("admission_029");
    let store = db.store();

    for bad in [
        json!({"type": "admission.waiting", "kind": "execution", "measure": "slice", "envelope_bytes": 1, "measured_bytes": 2, "threshold_bytes": 1}),
        json!({"type": "admission.waiting", "kind": "gate", "measure": "disk", "task": 1, "envelope_bytes": 1, "measured_bytes": 2, "threshold_bytes": 1}),
        json!({"type": "admission.admitted", "kind": "execution", "agent_id": "a", "session_id": "s", "command_id": 7, "envelope_bytes": 1, "waited_ms": -1}),
        json!({"type": "admission.admitted", "kind": "gate", "envelope_bytes": 1, "waited_ms": 10}),
    ] {
        assert!(store.host_record(&bad).is_err(), "expected refusal: {bad}");
    }

    assert_eq!(
        store
            .admission_open_wait("execution", "command_id", 42)
            .unwrap(),
        None
    );
    store
        .host_record(&json!({
            "type": "admission.waiting",
            "kind": "execution",
            "agent_id": "agent_resident_late",
            "session_id": "session_resident_late",
            "command_id": 42,
            "envelope_bytes": 100_663_296_u64,
            "measure": "slice",
            "measured_bytes": 60_000_000_u64,
            "threshold_bytes": 50_331_648_u64,
        }))
        .unwrap();
    assert!(
        store
            .admission_open_wait("execution", "command_id", 42)
            .unwrap()
            .is_some()
    );
    store
        .host_record(&json!({
            "type": "admission.admitted",
            "kind": "execution",
            "agent_id": "agent_resident_late",
            "session_id": "session_resident_late",
            "command_id": 42,
            "envelope_bytes": 100_663_296_u64,
            "waited_ms": 1250,
        }))
        .unwrap();
    assert_eq!(
        store
            .admission_open_wait("execution", "command_id", 42)
            .unwrap(),
        None
    );

    store
        .host_record(&json!({
            "type": "admission.waiting",
            "kind": "gate",
            "task": 9,
            "envelope_bytes": 33_554_432_u64,
            "measure": "host",
            "measured_bytes": 16_000_000_u64,
            "threshold_bytes": 33_554_432_u64,
        }))
        .unwrap();
    assert!(
        store
            .admission_open_wait("gate", "task", 9)
            .unwrap()
            .is_some()
    );
    store
        .host_record(&json!({
            "type": "admission.admitted",
            "kind": "gate",
            "task": 9,
            "envelope_bytes": 33_554_432_u64,
            "waited_ms": 500,
        }))
        .unwrap();
    assert_eq!(store.admission_open_wait("gate", "task", 9).unwrap(), None);
}
