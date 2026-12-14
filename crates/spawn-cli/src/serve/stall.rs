//! Server stall watchdog reported on SSE reconnect (`event: ready`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

const TICK: Duration = Duration::from_millis(500);
const STALL: Duration = Duration::from_millis(3_500);
const RECENT_MS: i64 = 300_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct RecentStall {
    pub duration_ms: u64,
    pub detected_at_ms: i64,
    pub load_1m: Option<f64>,
    pub cpu_count: Option<u32>,
}

fn parse_load_1m(text: &str) -> Option<f64> {
    let load: f64 = text.split_whitespace().next()?.parse().ok()?;
    (load.is_finite() && load >= 0.0).then_some(load)
}

#[derive(Debug, Default)]
struct StallTracker(Mutex<Option<RecentStall>>);

impl StallTracker {
    fn record(&self, elapsed: Duration, detected_at_ms: i64) {
        let stall = RecentStall {
            duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            detected_at_ms,
            load_1m: std::fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|text| parse_load_1m(&text)),
            cpu_count: thread::available_parallelism()
                .ok()
                .and_then(|cores| u32::try_from(cores.get()).ok()),
        };
        if let Ok(mut latest) = self.0.lock() {
            *latest = Some(stall);
        }
    }

    fn recent(&self, now_ms: i64, max_age_ms: i64) -> Option<RecentStall> {
        self.0
            .lock()
            .ok()?
            .as_ref()
            .filter(|stall| (0..=max_age_ms).contains(&(now_ms - stall.detected_at_ms)))
            .cloned()
    }
}

static TRACKER: StallTracker = StallTracker(Mutex::new(None));

pub(super) fn recent() -> Option<RecentStall> {
    TRACKER.recent(now_ms(), RECENT_MS)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

pub(super) struct StallWatchdog {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StallWatchdog {
    pub(super) fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("serve-stall-watch".to_string())
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    let began = Instant::now();
                    thread::sleep(TICK);
                    let elapsed = began.elapsed();
                    if elapsed >= STALL {
                        TRACKER.record(elapsed, now_ms());
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }
}

impl Drop for StallWatchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_is_recent_for_five_minutes_only() {
        let tracker = StallTracker::default();
        assert_eq!(tracker.recent(1_000, RECENT_MS), None, "nothing recorded");
        tracker.record(Duration::from_millis(4_200), 10_000);
        let stall = tracker
            .recent(10_000 + RECENT_MS, RECENT_MS)
            .expect("on the edge");
        assert_eq!((stall.duration_ms, stall.detected_at_ms), (4_200, 10_000));
        assert_eq!(
            tracker.recent(10_001 + RECENT_MS, RECENT_MS),
            None,
            "expired"
        );
        assert_eq!(tracker.recent(9_999, RECENT_MS), None, "from the future");
    }

    #[test]
    fn the_threshold_is_three_seconds_over_the_tick() {
        assert_eq!(STALL, TICK + Duration::from_secs(3));
    }

    #[test]
    fn loadavg_parses_valid_text_and_rejects_malformed() {
        assert_eq!(parse_load_1m("25.40 18.12 12.01 4/1920 9981\n"), Some(25.4));
        assert_eq!(parse_load_1m("0.00 0.00 0.00"), Some(0.0));
        assert_eq!(parse_load_1m("-1.0 1.0 1.0"), None);
        assert_eq!(parse_load_1m("NaN 1.0 1.0"), None);
        assert_eq!(parse_load_1m(""), None);
    }

    #[test]
    fn the_watchdog_stops_when_dropped() {
        let started = Instant::now();
        drop(StallWatchdog::start());
        assert!(started.elapsed() < STALL, "drop joins within one tick");
    }
}
