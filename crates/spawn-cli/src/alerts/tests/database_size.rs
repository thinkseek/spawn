#![cfg(test)]
use super::super::Event;
use super::super::databases::{ratio_of, size_text};
use super::{commit, decided, fires, monitor};
use serde_json::json;

const MB: u64 = 1024 * 1024;

#[test]
fn database_size_floor_ratio_and_clear_contract() {
    assert_eq!(ratio_of(2048 * MB, 100 * MB), Some(20.5));
    assert_eq!(size_text(2048 * MB), "2.0 GB");
    assert_eq!(size_text(512 * MB), "512.0 MB");
    let mut m = monitor();
    let check = |mon: &super::super::Monitor, live: serde_json::Value| {
        let (mut out, mut lines) = (Vec::new(), Vec::new());
        mon.database_events(1000, Ok(live), &[], &mut out, &mut lines);
        decided(mon, out)
    };
    // Under floor -> nothing; over floor & ratio -> fires; back under -> clears.
    assert!(
        check(
            &m,
            json!({"name": "spawn", "bytes": 512 * MB, "schemas": 0, "log_bytes": MB, "tables": []})
        )
        .is_empty()
    );
    let fired = check(
        &m,
        json!({"name": "spawn", "bytes": 2048 * MB, "schemas": 0, "log_bytes": 100 * MB, "tables": []}),
    );
    assert_eq!(fires(&fired).len(), 1);
    commit(&mut m, &fired);
    let cleared = check(
        &m,
        json!({"name": "spawn", "bytes": 2048 * MB, "schemas": 0, "log_bytes": 500 * MB, "tables": []}),
    );
    assert!(cleared.iter().any(|e| matches!(e, Event::Clear { .. })));
}
