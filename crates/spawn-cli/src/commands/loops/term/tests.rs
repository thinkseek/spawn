//! The collectors live only as long as a leader's term: dropping them (the
//! lead given up) ends their threads, read from this process's task list.

use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use super::Collectors;
use crate::cost;
#[cfg(target_os = "linux")]
use spawn_postgres::LoopFence;

/// This process's threads named `name` (Linux: `/proc/self/task/*/comm`).
#[cfg(target_os = "linux")]
fn threads(name: &str) -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |tasks| {
        tasks
            .filter_map(Result::ok)
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|comm| comm.trim_end() == name)
            })
            .count()
    })
}

#[test]
#[cfg(target_os = "linux")]
fn the_cost_collectors_end_once_their_term_gives_the_lead_up() {
    let root = crate::storage::tests::scratch("term-root");
    let home = crate::storage::tests::scratch("term-home");
    let prices = cost::Prices::parse("{}").expect("no prices");
    // A term's captured fence, threaded into the collectors exactly as
    // `Recipe::build` threads its `fence`.
    let fence = LoopFence::new("test-oid:0/1", 1);
    // A term's collectors as `Collectors::start` makes them, but for the
    // engines' probe (it would run the host's engine programs).
    let collectors = Collectors::over(|stop| {
        cost::archive::start(Some(root.as_path()), &prices, stop, &fence);
        cost::sessions::start(
            Some(home.clone()),
            Some(root.as_path()),
            &prices,
            stop,
            &fence,
        );
    });
    // The sessions' count waits an hour (or a retry) between its passes:
    // it is there until stopped, whether the database answers or not.
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads("cost-sessions") == 0 {
        assert!(Instant::now() < deadline, "the sessions' collector started");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The term gives the lead up: its runtime, these with it, is dropped.
    drop(collectors);
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads("cost-sessions") + threads("cost-archive") > 0 {
        assert!(
            Instant::now() < deadline,
            "a dropped term's collectors end within a second of their wait"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(home).ok();
}

#[test]
fn a_stopped_rest_returns_at_once_and_an_unstopped_one_waits_it_out() {
    let stop = std::sync::atomic::AtomicBool::new(true);
    let started = Instant::now();
    assert!(cost::rest(&stop, Duration::from_hours(1)));
    assert!(started.elapsed() < Duration::from_secs(1));
    let going = std::sync::atomic::AtomicBool::new(false);
    assert!(!cost::rest(&going, Duration::from_millis(30)));
}
