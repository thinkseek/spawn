#![cfg(test)]

//! The replay cache blob: what it reads back, what it refuses, and the

use serde_json::json;

use super::{Cursor, merge_counts, unwrap, wrap};

#[test]
fn a_blob_reads_back_and_any_change_is_refused() {
    let counts = json!({"total_rows": 3, "through_seq": 9});
    let cursor = Cursor {
        seq: 9,
        event: 42,
        payload: "ab".repeat(32),
    };
    let blob = wrap(&cursor, &counts, b"spawn-replay-v1 sha256:00\n{}");
    let (read_cursor, read, checkpoint) = unwrap(&blob).expect("reads back");
    assert_eq!((&read_cursor, &read), (&cursor, &counts));
    assert_eq!(checkpoint, b"spawn-replay-v1 sha256:00\n{}");
    for at in [0, blob.len() / 2, blob.len() - 1] {
        let mut damaged = blob.clone();
        damaged[at] ^= 0x01;
        assert!(unwrap(&damaged).is_err(), "a flip at {at} is refused");
    }
    assert!(unwrap(b"").is_err());
    assert!(unwrap(b"spawn-replay-v1 sha256:00\n{}").is_err());
    let body = b"{}\nspawn-replay-v1 sha256:00\n{}";
    let mut v1 = format!(
        "spawn-replay-cache-v1 9 {}\n",
        spawn_core::coord::Sha256::of(body)
    )
    .into_bytes();
    v1.extend_from_slice(body);
    assert!(unwrap(&v1).is_err());
    let empty = wrap(&Cursor::empty(), &counts, b"x");
    assert_eq!(unwrap(&empty).expect("reads back").0, Cursor::empty());
}

#[test]
fn counts_of_two_parts_are_the_whole_streams() {
    let before = json!({"through_seq": 10, "total_rows": 10, "parsed_rows": 9, "warnings": 1,
                        "unknown_variants": 1, "parse_errors": 0,
                        "by_kind": {"future.v99": 1}});
    let after = json!({"through_seq": 14, "total_rows": 4, "parsed_rows": 3, "warnings": 1,
                       "unknown_variants": 0, "parse_errors": 1,
                       "by_kind": {"future.v99": 0, "<null>": 1}});
    assert_eq!(
        merge_counts(&before, &after),
        json!({"through_seq": 14, "total_rows": 14, "parsed_rows": 12, "warnings": 2,
               "unknown_variants": 1, "parse_errors": 1,
               "by_kind": {"future.v99": 1, "<null>": 1}})
    );
    let empty = json!({"through_seq": null, "total_rows": 0, "parsed_rows": 0, "warnings": 0,
                       "unknown_variants": 0, "parse_errors": 0, "by_kind": {}});
    assert_eq!(merge_counts(&before, &empty)["through_seq"], json!(10));
}

#[test]
fn in_memory_replay_matches_full_replay_cold_warm_advanced_and_reset() {
    struct Disk(std::cell::RefCell<Vec<Vec<u8>>>);
    impl super::ReplayCache for Disk {
        fn load(&self, _: &str) -> Option<Vec<u8>> {
            self.0.borrow().last().cloned()
        }
        fn save(&self, _: &str, bytes: &[u8]) -> Result<(), String> {
            self.0.borrow_mut().push(bytes.to_vec());
            Ok(())
        }
    }
    let (store, _schema) = crate::testing::common::store("replay_memory");
    let (cache, stream) = (
        super::MemoryReplayCache::new(),
        store.replay_stream(false).unwrap(),
    );
    let cursor = || cache.0.lock().unwrap()[&stream].0.clone();
    let check = |mission| {
        let full = store.replay_episodes(mission, false).unwrap();
        assert_eq!(
            store
                .replay_episodes_in_memory(mission, false, &cache)
                .unwrap(),
            full
        );
    };
    let m = store
        .mission_add("RC", &json!(["/tmp/rc.git"]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "task", "default")
        .unwrap();
    check(None);
    let cold = cursor();
    check(None);
    assert!(
        cold.seq > 0 && cursor() == cold,
        "a warm hit keeps its cursor"
    );
    store.task_delivered(t, 1).unwrap();
    store.task_cancel(t).unwrap();
    check(Some(m));
    assert!(cursor().seq > cold.seq, "the tail advanced the cursor");
    if let Some(entry) = cache.0.lock().unwrap().get_mut(&stream) {
        (entry.0.payload, entry.1) = ("0".repeat(64), spawn_core::control::ReplayState::default());
    }
    check(None);
    assert_ne!(
        cursor().payload,
        "0".repeat(64),
        "a reset log refolds in full"
    );
    let disk = Disk(std::cell::RefCell::default());
    store.replay_state_cached(false, &disk).unwrap();
    let path = store.replay_state_cached(false, &disk).unwrap().2;
    assert!(matches!(path, super::ReplayPath::Resumed { tail: 0, .. }));
    assert_eq!(
        disk.0.borrow().len(),
        1,
        "an empty tail saves no checkpoint"
    );
}

#[test]
fn batched_log_stripped_replay_matches_full_stream_replay() {
    let (store, _schema) = crate::testing::common::store("replay_batched_log");
    let m = store
        .mission_add("Batched", &json!(["/tmp/b.git"]), "human")
        .unwrap();
    let t1 = store
        .task_assign(m, "ephemeral", "w1", "task-1", "default")
        .unwrap();
    let t2 = store
        .task_assign(m, "ephemeral", "w2", "task-2", "default")
        .unwrap();
    let huge_log = "x".repeat(65_536);
    let gated = json!({
        "type": "task.gated",
        "id": t1,
        "verdict": "accepted",
        "revision": 0,
        "base": "a".repeat(40),
        "candidate": "b".repeat(40),
        "log": huge_log,
    });
    store
        .query_scalar::<i64>("select spawn_control_record($1)", &[&gated])
        .unwrap();
    store.task_delivered(t2, 1).unwrap();
    store.task_cancel(t2).unwrap();

    let (records, full_meta) = store.control_record_stream(false).unwrap();
    let expected = crate::missions::episodes_summary(
        spawn_core::control::replay_task_episodes(&records),
        None,
        &full_meta,
    );

    let mut batched_state = spawn_core::control::ReplayState::default();
    let (parsed, batched_meta) = store
        .fold_control_record_stream_batched(false, None, 2, &mut batched_state)
        .unwrap();
    assert_eq!(parsed, records.len());
    assert_eq!(batched_meta, full_meta);
    let batched =
        crate::missions::episodes_summary(batched_state.into_episodes(), None, &batched_meta);
    assert_eq!(batched, expected);

    assert_eq!(store.replay_episodes(None, false).unwrap(), expected);
    let cache = super::MemoryReplayCache::new();
    assert_eq!(
        store
            .replay_episodes_in_memory(None, false, &cache)
            .unwrap(),
        expected
    );
}
