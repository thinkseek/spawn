//! The collectors live only as long as a leader's term: dropping them (the
//! lead given up) ends their threads, read from this process's task list.

use std::time::{Duration, Instant};

use crate::cost;

/// This process's threads named `name` (Linux: `/proc/self/task/*/comm`).
#[cfg(target_os = "linux")]
fn threads(name: &str) -> usize {
    std::fs::read_dir("/proc/self/task")
        .map(|tasks| {
            tasks
                .filter_map(Result::ok)
                .filter(|task| {
                    std::fs::read_to_string(task.path().join("comm"))
                        .is_ok_and(|comm| comm.trim_end() == name)
                })
                .count()
        })
        .unwrap_or(0)
}

#[test]
#[cfg(target_os = "linux")]
fn the_cost_collectors_end_once_their_term_gives_the_lead_up() {
    let root = crate::storage::tests::scratch("term-root");
    let home = crate::storage::tests::scratch("term-home");
    let prices = cost::Prices::parse("{}").expect("no prices");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    cost::archive::start(Some(root.as_path()), &prices, &stop);
    cost::sessions::start(Some(home.clone()), Some(root.as_path()), &prices, &stop);
    // The sessions' count waits an hour (or a retry) between its passes:
    // it is there until stopped, whether the database answers or not.
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads("cost-sessions") == 0 {
        assert!(Instant::now() < deadline, "the sessions' collector started");
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads("cost-sessions") + threads("cost-archive") > 0 {
        assert!(
            Instant::now() < deadline,
            "a stopped collector ends within a second of its wait"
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
    assert!(cost::rest(&stop, Duration::from_secs(3600)));
    assert!(started.elapsed() < Duration::from_secs(1));
    let going = std::sync::atomic::AtomicBool::new(false);
    assert!(!cost::rest(&going, Duration::from_millis(30)));
}
