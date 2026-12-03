//! Tests for the housekeeping engine ported from the merged main line:
//! slow-pass accounting, the `Beside` thread lifecycle (waits that hold up
//! nothing, reconnect after a lost connection, bounded cancel on stop), the
//! held-watermark wait, the mark-only-on-success cost retry, the
//! spin-avoiding bridge due table, and the wake-aware wait/reload handle.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::{
    Beside, COST_RETRY_MS, HkReload, Lease, Passed, WATERMARK_HELD_WAIT, Worked, beside,
    bridge_due, cost_step, held_wait, said, wait_or_wake,
};
use crate::commands::loops::Step;

/// A pass under the bound says nothing; one at or over it says its total
/// and every phase, slowest first.
#[test]
fn a_slow_pass_says_where_its_time_went() {
    let laps = [
        ("bridge.work", Duration::from_millis(1_200)),
        ("dispatch", Duration::from_secs(58)),
        ("observer", Duration::from_millis(300)),
    ];
    let bound = Duration::from_secs(5);
    assert_eq!(said(Duration::from_millis(4_999), &laps, bound), None);
    assert_eq!(
        said(Duration::from_mins(1), &laps, bound).as_deref(),
        Some("loop: slow pass 60000 ms: dispatch 58000 ms, bridge.work 1200 ms, observer 300 ms")
    );
}

/// Work beside the passes for the tests: each pass sends `entered`, waits
/// for `release` when it has one, and loses its connection while `failing`
/// passes remain (and fails its first `failing_opens` opens); `finish` is
/// recorded.
struct Probe {
    opens: Arc<AtomicUsize>,
    passes: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
    entered: Option<std::sync::mpsc::Sender<()>>,
    release: Option<std::sync::mpsc::Receiver<()>>,
    failing_opens: usize,
    failing: usize,
}

impl Probe {
    fn new() -> Self {
        Self {
            opens: Arc::new(AtomicUsize::new(0)),
            passes: Arc::new(AtomicUsize::new(0)),
            finished: Arc::new(AtomicBool::new(false)),
            entered: None,
            release: None,
            failing_opens: 0,
            failing: 0,
        }
    }
}

impl Beside for Probe {
    type Store = usize;

    fn open(&mut self) -> Result<usize, String> {
        let opened = self.opens.fetch_add(1, Ordering::SeqCst);
        if opened < self.failing_opens {
            Err("unreachable".to_string())
        } else {
            Ok(opened)
        }
    }

    fn pass(&mut self, connection: &usize) -> Passed {
        if let Some(entered) = &self.entered {
            let _ = entered.send(());
        }
        if let Some(release) = &self.release {
            // Waits as a lock wait would, until the test lets it go.
            let _ = release.recv();
        }
        let pass = self.passes.fetch_add(1, Ordering::SeqCst);
        Passed {
            lines: Vec::new(),
            lost: (pass < self.failing)
                .then(|| format!("pass {pass} over connection {connection}")),
        }
    }

    fn finish(&mut self, _bound: Duration) {
        self.finished.store(true, Ordering::SeqCst);
    }
}

/// Whether `what` holds within 10 s.
fn within(what: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !what() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// The housekeeping runs beside the passes: a pass of it that waits (a lock
/// held for minutes, a remote database) holds up neither its start nor its
/// caller, and once the wait is over it goes on.
#[test]
fn housekeeping_that_waits_holds_up_nothing() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let mut probe = Probe::new();
    probe.release = Some(held);
    let passes = Arc::clone(&probe.passes);
    let started = Instant::now();
    let mut running = beside(
        "test-housekeeping-waits",
        Duration::from_millis(10),
        probe,
        Box::new(|| {}),
        None,
    )
    .expect("the thread starts");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "starting it waits for no pass"
    );
    // The caller's own work goes on while the housekeeping waits.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(passes.load(Ordering::SeqCst), 0, "still waiting");
    release.send(()).expect("release");
    assert!(within(|| passes.load(Ordering::SeqCst) == 1));
    // The next pass waits again; a closed channel ends that wait.
    drop(release);
    assert!(running.stop_within(Duration::from_secs(10)));
}

/// A housekeeping pass that lost its connection opens a new one next time,
/// as a connection that cannot be opened is tried again.
#[test]
fn housekeeping_that_fails_opens_its_connection_again() {
    let mut probe = Probe::new();
    probe.failing_opens = 1;
    probe.failing = 3;
    let (opens, passes) = (Arc::clone(&probe.opens), Arc::clone(&probe.passes));
    let mut running = beside(
        "test-housekeeping-fails",
        Duration::from_millis(1),
        probe,
        Box::new(|| {}),
        None,
    )
    .expect("the thread starts");
    // One failed open, one open per lost pass, then one that holds.
    assert!(within(|| passes.load(Ordering::SeqCst) >= 6));
    assert!(running.stop_within(Duration::from_secs(10)));
    assert_eq!(
        opens.load(Ordering::SeqCst),
        5,
        "1 failed + 3 lost + 1 kept"
    );
}

/// The loop's stop while the housekeeping waits in a call: the cancel
/// reaches it at once (the storage-bytes script is killed), the wait for
/// its thread is bounded, and once the call returns the thread ends and
/// finishes what it started.
#[test]
fn a_stop_while_housekeeping_waits_is_bounded_and_cancels_it() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (entered, inside) = std::sync::mpsc::channel::<()>();
    let mut probe = Probe::new();
    probe.release = Some(held);
    probe.entered = Some(entered);
    let finished = Arc::clone(&probe.finished);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel = Arc::clone(&cancelled);
    let mut running = beside(
        "test-housekeeping-stop",
        Duration::from_millis(10),
        probe,
        Box::new(move || cancel.store(true, Ordering::SeqCst)),
        None,
    )
    .expect("the thread starts");
    inside
        .recv_timeout(Duration::from_secs(10))
        .expect("in its pass");
    let asked = Instant::now();
    assert!(
        !running.stop_within(Duration::from_millis(200)),
        "still in its call"
    );
    assert!(asked.elapsed() < Duration::from_secs(2), "bounded");
    assert!(cancelled.load(Ordering::SeqCst), "cancelled at once");
    assert!(!finished.load(Ordering::SeqCst));
    // Left once: the drop waits for it no more (not a second bound).
    let dropped = Instant::now();
    drop(running);
    assert!(
        dropped.elapsed() < Duration::from_millis(100),
        "the drop did not wait again: {:?}",
        dropped.elapsed()
    );
    // Once its call returns, the thread ends and finishes what it began.
    release.send(()).expect("release");
    assert!(within(|| finished.load(Ordering::SeqCst)), "and finishes");
}

/// A Beside whose `open` signals `entered` and then blocks on `release`,
/// standing in for a slow fenced store open. Its `pass` counts; the
/// post-open stop recheck must ensure it never runs after a stop during
/// the open.
struct OpenBlockProbe {
    entered: Option<std::sync::mpsc::Sender<()>>,
    release: Option<std::sync::mpsc::Receiver<()>>,
    passes: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
}

impl Beside for OpenBlockProbe {
    type Store = usize;

    fn open(&mut self) -> Result<usize, String> {
        if let Some(entered) = &self.entered {
            let _ = entered.send(());
        }
        if let Some(release) = &self.release {
            // Blocks as a slow connect/fence application would.
            let _ = release.recv();
        }
        Ok(7)
    }

    fn pass(&mut self, _store: &usize) -> Passed {
        self.passes.fetch_add(1, Ordering::SeqCst);
        Passed::default()
    }

    fn finish(&mut self, _bound: Duration) {
        self.finished.store(true, Ordering::SeqCst);
    }
}

/// A stop set while `open` is still blocked: the bounded stop wait times
/// out with the thread in open, and once the open returns the post-open
/// recheck ends the thread BEFORE any pass runs; `finish` still runs.
#[test]
fn a_stop_set_during_open_skips_the_pass_and_ends_the_thread() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (entered, inside) = std::sync::mpsc::channel::<()>();
    let passes = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let probe = OpenBlockProbe {
        entered: Some(entered),
        release: Some(held),
        passes: Arc::clone(&passes),
        finished: Arc::clone(&finished),
    };
    let mut running = beside(
        "test-housekeeping-open-stop",
        Duration::from_millis(10),
        probe,
        Box::new(|| {}),
        None,
    )
    .expect("the thread starts");
    inside
        .recv_timeout(Duration::from_secs(10))
        .expect("the open was entered");
    assert!(
        !running.stop_within(Duration::from_millis(300)),
        "the thread is still blocked in open"
    );
    assert_eq!(
        passes.load(Ordering::SeqCst),
        0,
        "no pass before the open returns"
    );
    // The slow open completes; the recheck sees the stop and skips the pass.
    release.send(()).expect("let the open return");
    assert!(
        within(|| finished.load(Ordering::SeqCst)),
        "the thread reaches finish after the post-open stop"
    );
    assert_eq!(
        passes.load(Ordering::SeqCst),
        0,
        "the stop during open skips the pass entirely"
    );
    drop(running);
}

/// After a pass whose watermark an open transaction held back, the wait is
/// [`WATERMARK_HELD_WAIT`] at most; otherwise the pause stands.
#[test]
fn a_held_watermark_shortens_the_wait() {
    let interval = Duration::from_millis(500);
    assert_eq!(held_wait(interval, true), WATERMARK_HELD_WAIT);
    assert_eq!(held_wait(interval, false), interval);
    let short = Duration::from_millis(20);
    assert_eq!(held_wait(short, true), short, "never longer than it was");
}

/// A cost fold that failed keeps the step's mark: the next pass, on the
/// same watermark, folds again; one that succeeded is not run again until
/// the watermark moves.
#[test]
fn a_failed_cost_fold_is_folded_again_at_the_same_watermark() {
    let mut step = Step::new();
    let failed = cost_step(&mut step, 7, 1_000, || Err("cost: gone".to_string()));
    assert_eq!(failed, Err("cost: gone".to_string()));
    assert_eq!(step.mark(), None, "the mark did not move");
    let mut ran = false;
    let again = cost_step(&mut step, 7, 1_001, || {
        ran = true;
        Ok(Some("cost: recorded 2 model calls".to_string()))
    });
    assert!(ran, "the same watermark folds again");
    assert_eq!(again, Ok(Some("cost: recorded 2 model calls".to_string())));
    assert_eq!(step.mark(), Some(7));
    let quiet = cost_step(&mut step, 7, 1_002, || panic!("not run"));
    assert_eq!(quiet, Ok(None));
    // A failure on a later watermark keeps the earlier mark: due again.
    let failed = cost_step(&mut step, 8, 2_000, || Err("cost: gone".to_string()));
    assert!(failed.is_err());
    assert_eq!(step.mark(), Some(7));
    assert!(step.runs(8, 2_001));

    // A step that had acted on the watermark and was due by its clock:
    // a failure on that same watermark is tried again COST_RETRY_MS
    // later, not before.
    let mut step = Step::new();
    step.ran(9, Some(3_000));
    let failed = cost_step(&mut step, 9, 3_000, || Err("cost: gone".to_string()));
    assert!(failed.is_err());
    let early = cost_step(&mut step, 9, 3_000 + COST_RETRY_MS - 1, || {
        panic!("not before its retry")
    });
    assert_eq!(early, Ok(None));
    let mut retried = false;
    let on_time = cost_step(&mut step, 9, 3_000 + COST_RETRY_MS, || {
        retried = true;
        Ok(None)
    });
    assert_eq!(on_time, Ok(None));
    assert!(retried, "tried again at its retry");
}

/// The Bridge's next due time after a round: never "now" for a lease
/// already due that the round claimed nothing of (a command waiting
/// behind one in flight: lease 0), so the loop does not spin; a round
/// that claimed and may claim more runs again at once; a lease to come
/// is waited for exactly.
#[test]
fn the_bridge_never_spins_on_a_command_it_cannot_claim() {
    let interval = Duration::from_secs(1);
    let round = |more, commands| Worked {
        now: 1_000,
        at: 1_010,
        more,
        commands,
    };
    assert_eq!(
        bridge_due(round(false, 0), Lease::Read(Some(0)), interval),
        Some(2_010),
        "lease 0, nothing claimed: a pass interval later"
    );
    assert_eq!(
        bridge_due(round(true, 0), Lease::Read(Some(0)), interval),
        Some(2_010)
    );
    assert_eq!(
        bridge_due(round(true, 2), Lease::Read(Some(0)), interval),
        Some(1_000),
        "claimed, more to claim: at once"
    );
    assert_eq!(
        bridge_due(round(false, 0), Lease::Read(Some(5_000)), interval),
        Some(5_000),
        "a lease to come, exactly"
    );
    assert_eq!(
        bridge_due(round(false, 0), Lease::Read(None), interval),
        None
    );
    assert_eq!(
        bridge_due(round(true, 1), Lease::Unread, interval),
        Some(1_000)
    );
    assert_eq!(
        bridge_due(round(true, 0), Lease::Unread, interval),
        Some(2_010)
    );
    assert_eq!(bridge_due(round(false, 0), Lease::Unread, interval), None);
}

/// A step's answer that could not reach the database loses the
/// connection; any other error is a line alone.
#[test]
fn an_unreachable_step_loses_the_housekeeping_connection() {
    let mut passed = Passed::default();
    passed.said(Ok(Some("storage: sampled".to_string())));
    passed.said(Err("grading: refused".to_string()));
    assert!(passed.lost.is_none());
    let unreachable = format!(
        "cost: {}",
        spawn_core::port::StoreError::Unreachable("x".to_string())
    );
    passed.said(Err(unreachable.clone()));
    assert_eq!(passed.lost.as_deref(), Some(unreachable.as_str()));
    assert_eq!(passed.lines.len(), 3);
}

/// The wake flag cuts a between-pass wait to polling granularity and is
/// consumed; with no wake the full pause is waited; the stop flag wins.
#[test]
fn a_wake_flag_cuts_the_housekeeping_wait_short() {
    let stop = AtomicBool::new(false);
    let wake = AtomicBool::new(false);
    let started = Instant::now();
    assert!(
        !wait_or_wake(Duration::from_millis(60), &stop, Some(&wake)),
        "the full pause elapses with no signal"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(50),
        "waited for the pause: {:?}",
        started.elapsed()
    );

    wake.store(true, Ordering::SeqCst);
    let started = Instant::now();
    assert!(
        !wait_or_wake(Duration::from_secs(30), &stop, Some(&wake)),
        "a wake ends the wait as a timeout-like pass"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the wake cut the wait short: {:?}",
        started.elapsed()
    );
    assert!(
        !wake.load(Ordering::SeqCst),
        "the wake flag is consumed by the wait"
    );

    stop.store(true, Ordering::SeqCst);
    assert!(
        wait_or_wake(Duration::from_secs(30), &stop, Some(&wake)),
        "stop wins over the long pause"
    );
}

/// A disk-threshold reload is queued on the shared handle, applied at the
/// next housekeeping pass to its monitor, and makes the alerts step due;
/// an empty drain changes nothing.
#[test]
fn hk_reload_applies_pending_disk_thresholds_and_makes_alerts_due() {
    let hk = HkReload::new();
    let (mut alerting, _warnings) = crate::alerts::Monitor::from_env();
    let mut alerts = Step::new();
    alerts.ran(7, None);
    assert!(!alerts.runs(7, 1_000), "a settled alerts step is not due");

    hk.push_disk(11, 22);
    assert!(hk.wake_flag().load(Ordering::SeqCst), "the wait is woken");
    hk.drain_disk(&mut alerting, &mut alerts);
    assert_eq!(alerting.disk_thresholds(), (11, 22));
    assert!(
        alerts.runs(7, 1_000),
        "the moved thresholds make alerts due at once"
    );

    alerts.ran(7, Some(60_000));
    hk.drain_disk(&mut alerting, &mut alerts);
    assert_eq!(alerting.disk_thresholds(), (11, 22), "the pair stays");
    assert!(
        !alerts.runs(7, 1_000),
        "an empty drain does not wipe the planned clock"
    );
}
