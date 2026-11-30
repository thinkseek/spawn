#![cfg(test)]

//! The record of a finished pass over the engines (`record_engine_check`):
//! what a reader of the fleet trusts a running record by. None before the
//! Bridge took its name and looked at its engines; then one per
//! `ENGINE_CHECK_RECORD_MS`.

use std::sync::Arc;
use std::time::Duration;

use super::fakes::RecordedQueue;
use super::{Bridge, BridgeConfig};
use crate::bridge::config::ENGINE_CHECK_RECORD_MS;
use crate::memory::MemoryStore;
use crate::time::{ManualClock, Timestamp};

#[test]
fn a_bridge_records_its_engine_check_after_a_pass_never_at_its_recovery() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let queue = RecordedQueue::new(store.clone());
    let checks = || queue.engine_checks.lock().expect("checks").clone();
    let mut bridge = Bridge::new(
        store.clone(),
        queue.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock.clone());
    // Taking the name and replaying the log is no look at an engine.
    bridge.recover().expect("recover");
    bridge.work().expect("work");
    assert!(checks().is_empty(), "nothing checked before a pass");
    bridge.poll().expect("poll");
    assert_eq!(checks(), ["tester"], "its first pass is recorded");
    bridge.poll().expect("poll");
    assert_eq!(checks().len(), 1, "within the interval: no second record");
    clock.advance(Duration::from_millis(
        u64::try_from(ENGINE_CHECK_RECORD_MS).expect("ms"),
    ));
    bridge.poll().expect("poll");
    assert_eq!(checks().len(), 2, "one per interval");
}

#[test]
fn a_bridge_that_owns_no_name_records_no_engine_check() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let queue = RecordedQueue::new(store.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        queue.clone(),
        store.clone(),
        store,
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    bridge.poll().expect("poll");
    assert!(queue.engine_checks.lock().expect("checks").is_empty());
}
