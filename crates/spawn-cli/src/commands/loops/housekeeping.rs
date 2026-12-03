//! The loop's housekeeping, run on a thread of its own **inside one leader
//! term** ([`super::term::Runtime`] owns the [`Running`] handle and stops
//! and drains it when the term is dropped, while the leader lock session is
//! still held).
//!
//! It carries the steps that only record what happened — the cost fold, the
//! alerts monitor, the `host.storage` / `host.storage_bytes` /
//! `host.core_lines` samples, agent grading's upkeep and the untested-agy
//! notice — none of which the Bridge, the recovery or the dispatcher waits
//! for. A statement that takes minutes over a remote database, or a wait for
//! the cost record's lock while the archive or the sessions are counted,
//! holds up none of the passes' claims, deliveries and screens.
//!
//! The thread opens its own connection through
//! [`crate::config::open_store_with_fence`] with the term's CAPTURED
//! [`LoopFence`] (passed into [`Housekeeping::start_term`] from
//! [`super::term::Recipe::build`]), not the process-wide fence global: a
//! retired term's housekeeping thread whose stop timed out can therefore
//! never open a store carrying a newer term's fence. After the open
//! succeeds the stop flag is rechecked before any pass, so a stop that
//! landed during the (possibly slow) open skips the pass entirely; a stale
//! term's writes are in any case refused with `SPF01` exactly like the
//! term engine's.
//!
//! [`LoopFence`]: spawn_postgres::LoopFence
//!
//! The engine mechanisms here are the merged main line's:
//! [`bridge_due`]'s spin-avoidance table, [`held_wait`] for a watermark an
//! open transaction holds back, [`Laps`] slow-pass accounting, the
//! mark-only-moves-on-success [`cost_step`] retry contract, and the
//! [`Beside`]/[`Running`] thread lifecycle with a bounded drain.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use spawn_postgres::{LoopFence, PostgresStore};

use crate::{alerts, cost};

use super::{MAX_OUTAGE_INTERVALS, Step, backoff, now_ms};

/// What one round of the Bridge's work did, for [`bridge_due`].
#[derive(Debug, Clone, Copy)]
pub(super) struct Worked {
    /// The pass's time.
    pub(super) now: i64,
    /// The time the round ended.
    pub(super) at: i64,
    /// Its claim stopped at the per-tick limit.
    pub(super) more: bool,
    /// Commands it claimed.
    pub(super) commands: usize,
}

/// The queue's earliest lease, as a round of the Bridge's work read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lease {
    /// It could not be read.
    Unread,
    /// Read: the earliest lease's time (`None`: no command unfinished).
    Read(Option<i64>),
}

/// When the Bridge's step is next due after a round, by the queue's earliest
/// `lease`. A round that claimed something and may claim more runs
/// again at once; a lease still to come is waited for. A lease already due
/// that the round claimed nothing of (a command waiting behind one in
/// flight, or another shard's: `0`) is looked at again a pass interval
/// later, never at once: the loop must not spin on a command it cannot
/// claim (the append that frees it moves the watermark anyway).
pub(super) fn bridge_due(round: Worked, lease: Lease, interval: Duration) -> Option<i64> {
    let later = round
        .at
        .saturating_add(i64::try_from(interval.as_millis()).unwrap_or(i64::MAX));
    match lease {
        Lease::Unread if round.more && round.commands > 0 => Some(round.now),
        Lease::Unread if round.more => Some(later),
        Lease::Unread => None,
        Lease::Read(Some(due)) if due <= round.at => {
            if round.commands > 0 {
                Some(round.now)
            } else {
                Some(later)
            }
        }
        Lease::Read(due) => due,
    }
}

/// The longest wait after a pass whose watermark an open transaction held
/// back (a cost fold, any writer): the event it holds back is read this soon
/// after that transaction commits, not a pass interval later, and the
/// notification that announced it, already spent, is not waited for.
pub(super) const WATERMARK_HELD_WAIT: Duration = Duration::from_millis(100);

/// The wait after a pass: `pause`, at most [`WATERMARK_HELD_WAIT`] when the
/// watermark was `held`.
pub(super) fn held_wait(pause: Duration, held: bool) -> Duration {
    if held {
        pause.min(WATERMARK_HELD_WAIT)
    } else {
        pause
    }
}

/// A pass at least this long says where its time went ([`Laps::slow`]).
pub(super) const SLOW_PASS: Duration = Duration::from_secs(5);

/// Where one pass's time went: each phase that ran, and how long it took.
pub(super) struct Laps {
    started: Instant,
    last: Instant,
    phases: Vec<(&'static str, Duration)>,
}

impl Laps {
    pub(super) fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last: now,
            phases: Vec::new(),
        }
    }

    /// The phase `name` ended now: it took the time since the last one.
    pub(super) fn lap(&mut self, name: &'static str) {
        let now = Instant::now();
        self.phases
            .push((name, now.saturating_duration_since(self.last)));
        self.last = now;
    }

    /// The pass's line for the log when it took `at_least` or longer: its
    /// total and each phase's share, slowest first.
    pub(super) fn slow(&self, at_least: Duration) -> Option<String> {
        said(self.started.elapsed(), &self.phases, at_least)
    }
}

/// [`Laps::slow`]'s line for a pass of `total` made of `laps`.
fn said(total: Duration, laps: &[(&str, Duration)], at_least: Duration) -> Option<String> {
    if total < at_least {
        return None;
    }
    let mut slowest: Vec<&(&str, Duration)> = laps.iter().collect();
    slowest.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let phases: Vec<String> = slowest
        .iter()
        .map(|(name, took)| format!("{name} {} ms", took.as_millis()))
        .collect();
    Some(format!(
        "loop: slow pass {} ms: {}",
        total.as_millis(),
        phases.join(", ")
    ))
}

/// The longest the term's stop waits for what runs beside the passes to end
/// (a statement in flight, the storage-bytes script): a thread still in a
/// call past it is left to the process's exit, and the database rolls back
/// its open transaction.
const DRAIN: Duration = Duration::from_secs(10);

/// A failed cost fold is tried again this long after, at the latest (the
/// next change of the log tries it sooner).
const COST_RETRY_MS: i64 = 30_000;

/// The disk-threshold reload handle shared by the process-long
/// [`super::Fleet`] and the current leader term's [`Housekeeping`] thread.
///
/// A SIGHUP reload that moves `SPAWN_ALERT_DISK_*_GB` pushes the new pair
/// here and sets the wake flag: the housekeeping thread applies the pair at
/// the top of its next pass and makes its alerts step due at once, cutting
/// the between-pass wait short. A reload while this loop stands by leaves the
/// pair pending; the next term's housekeeping seeds its monitor from the
/// reloader's settings and drains the pending pair on its first pass.
pub(super) struct HkReload {
    wake: Arc<AtomicBool>,
    pending: Mutex<Option<(u64, u64)>>,
}

impl HkReload {
    /// The handle the fleet and every term's housekeeping share.
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            wake: Arc::new(AtomicBool::new(false)),
            pending: Mutex::new(None),
        })
    }

    /// Queue new free-space thresholds and wake the housekeeping wait.
    pub(super) fn push_disk(&self, low_gb: u64, ok_gb: u64) {
        *self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((low_gb, ok_gb));
        self.wake.store(true, Ordering::SeqCst);
    }

    /// The wake flag the beside thread's wait polls (consumed by the wait).
    fn wake_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.wake)
    }

    /// Apply a pending threshold change to `alerting` and make the alerts
    /// step due now. Called at the top of every housekeeping pass.
    pub(super) fn drain_disk(&self, alerting: &mut alerts::Monitor, alerts: &mut Step) {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((low_gb, ok_gb)) = pending {
            alerting.set_disk_thresholds(low_gb, ok_gb);
            alerts.due_now();
        }
    }
}

/// The loop's housekeeping for one leader term: the recording steps listed
/// in the module doc, each keeping the watermark/due-time rule it had.
pub(super) struct Housekeeping {
    /// The `host.storage` samples: at the term's start, then hourly
    /// ([`crate::storage::Sampler`]).
    storage: crate::storage::Sampler,
    /// The daily `host.storage_bytes` readings (objective 180): the real
    /// bytes on disk of each storage source, read outside every owner hold
    /// ([`crate::storage_bytes::Sampler`]).
    storage_bytes: crate::storage_bytes::Sampler,
    /// The `host.core_lines` samples (objective 090): at the term's start,
    /// then every `SPAWN_CORE_LINES_SAMPLE_SECS`
    /// ([`crate::core_lines_sample::Sampler`]).
    core_lines: crate::core_lines_sample::Sampler,
    /// Agent grading's upkeep (docs/agent-grading.md, "Upkeep"): calibration
    /// applied and the presets due an anti-starvation re-probe listed, on
    /// its own clock (`SPAWN_GRADING_UPKEEP_SECS`, [`crate::grading::Upkeep`]).
    grading: crate::grading::Upkeep,
    /// The loop's own alerts ([`alerts::Monitor`]): its records decide
    /// whether this pass has anything to do, on the same watermark and
    /// due-time rule as the other steps.
    alerting: alerts::Monitor,
    /// The prices the cost step records each model call at
    /// (`SPAWN_MODEL_PRICES`, read once at start; `Clone` for the thread).
    prices: cost::Prices,
    workspace_root: Option<PathBuf>,
    cost: Step,
    alerts: Step,
    interval: Duration,
    /// The process-long reload handle for disk thresholds.
    hk: Arc<HkReload>,
    /// This term's captured fence, applied to the store this thread opens
    /// (never re-read from the process-global after a newer term promotes).
    fence: LoopFence,
}

impl Housekeeping {
    /// Build the term's housekeeping from the environment's samplers, seeded
    /// with the reload's current disk thresholds, and start its thread.
    /// The environment warnings were already said at process start.
    pub(super) fn start_term(
        root: Option<&Path>,
        prices: cost::Prices,
        hk: Arc<HkReload>,
        disk: (u64, u64),
        interval: Duration,
        fence: &LoopFence,
    ) -> Result<Running, String> {
        let (mut alerting, _warnings) = alerts::Monitor::from_env();
        alerting.set_disk_thresholds(disk.0, disk.1);
        let (core_lines, _warnings) = crate::core_lines_sample::Sampler::from_env();
        let (grading, _warnings) = crate::grading::Upkeep::from_env();
        let housekeeping = Self {
            storage: crate::storage::Sampler::new(root),
            storage_bytes: crate::storage_bytes::Sampler::default(),
            core_lines,
            grading,
            alerting,
            prices,
            workspace_root: root.map(Path::to_path_buf),
            cost: Step::new(),
            alerts: Step::new(),
            interval,
            hk,
            fence: fence.clone(),
        };
        housekeeping.start()
    }

    /// Run beside the passes until the [`Running`] it returns is dropped.
    fn start(self) -> Result<Running, String> {
        let cancel = self.storage_bytes.canceller();
        let interval = self.interval;
        let wake = self.hk.wake_flag();
        beside(
            "loop-housekeeping",
            interval,
            self,
            Box::new(move || cancel.cancel()),
            Some(wake),
        )
    }

    /// One pass over `open`: apply a pending disk reload, read the
    /// watermark (an error ends the pass), then every step due. A step that
    /// could not reach the database is said, and the connection is opened
    /// again before the next pass.
    fn run_steps(&mut self, open: &Arc<PostgresStore>) -> Passed {
        let mut passed = Passed::default();
        self.hk.drain_disk(&mut self.alerting, &mut self.alerts);
        let watermark = match open.watermark() {
            Ok(watermark) => watermark,
            Err(error) => {
                passed.lost = Some(format!("watermark: {error}"));
                return passed;
            }
        };
        let now = now_ms();
        // The storage sample never fails a pass either: one that could not
        // be written is tried again a minute later.
        let storage = self.storage.check(open, now);
        passed.said(storage);
        // Nor the Core lines sample: its reading runs beside the passes and
        // one that could not be read or written is tried a minute later.
        let core_lines = self.core_lines.check(open, now);
        passed.said(core_lines);
        // Nor the daily storage reading (objective 180): its script runs
        // beside the passes, and a reading held off, or one that could not
        // be taken or written, is looked at again ten minutes later.
        let storage_bytes = self
            .storage_bytes
            .check(open, self.workspace_root.as_deref(), now);
        passed.said(storage_bytes);
        // Nor agent grading's upkeep: bounded to one run a period, and a run
        // that failed is said and tried again a minute later.
        let grading = self.grading.check(open, now);
        passed.said(grading);
        // The cost step before the alerts, so a budget's reading sees the
        // calls recorded so far.
        let prices = &self.prices;
        let cost = cost_step(&mut self.cost, watermark, now, || {
            cost::record(open, prices)
        });
        passed.said(cost);
        // The alerts: an error is said and tried again at the next check,
        // like the disk watch's.
        if self.alerts.runs(watermark, now) {
            let checked = self.alerting.check(open);
            self.alerts.ran(watermark, Some(self.alerting.due_ms()));
            match checked {
                Ok(more) => passed.lines.extend(more),
                Err(error) => passed.said(Err(format!("alerts: {error}"))),
            }
        }
        // An agy at a version Spawn was not checked against: one notice per
        // version, refusing nothing.
        passed
            .lines
            .extend(crate::serve::capabilities::alert_untested(open));
        passed
    }
}

impl Beside for Housekeeping {
    type Store = Arc<PostgresStore>;

    fn open(&mut self) -> Result<Self::Store, String> {
        crate::config::open_store_with_fence(Some(&self.fence)).map(Arc::new)
    }

    fn pass(&mut self, store: &Self::Store) -> Passed {
        self.run_steps(store)
    }

    fn finish(&mut self, bound: Duration) {
        if !self.storage_bytes.settle(bound) {
            eprintln!(
                "spawn loop: loop-housekeeping: the storage-bytes reading did not end within {} s",
                bound.as_secs()
            );
        }
    }
}

/// The cost step on `step`: `record` runs when the step runs at
/// `watermark`. Its mark moves to `watermark` only when the fold succeeded;
/// one that failed keeps the mark it had, so the next pass folds again
/// (and, on the same watermark, [`COST_RETRY_MS`] later at the latest).
fn cost_step(
    step: &mut Step,
    watermark: i64,
    now: i64,
    record: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    if !step.runs(watermark, now) {
        return Ok(None);
    }
    match record() {
        Ok(line) => {
            step.ran(watermark, None);
            Ok(line)
        }
        Err(error) => {
            step.due = Some(now.saturating_add(COST_RETRY_MS));
            Err(error)
        }
    }
}

/// What one pass beside the loop said, and whether it lost its connection.
#[derive(Debug, Default)]
struct Passed {
    lines: Vec<String>,
    /// The connection could not reach the database: said, and opened again
    /// before the next pass.
    lost: Option<String>,
}

impl Passed {
    /// A step's answer: its line, or its error as a line (an error that
    /// could not reach the database also loses the connection).
    fn said(&mut self, answer: Result<Option<String>, String>) {
        match answer {
            Ok(line) => self.lines.extend(line),
            Err(error) => {
                if spawn_core::port::is_unreachable(&error) && self.lost.is_none() {
                    self.lost = Some(error.clone());
                }
                self.lines.push(error);
            }
        }
    }
}

/// What runs beside the loop's passes on a thread of its own ([`beside`]).
trait Beside: Send + 'static {
    /// Its connection.
    type Store;
    /// Open a connection.
    fn open(&mut self) -> Result<Self::Store, String>;
    /// One pass over `store`.
    fn pass(&mut self, store: &Self::Store) -> Passed;
    /// The loop stops: end what it started beside itself, within `bound`.
    fn finish(&mut self, bound: Duration);
}

/// A thread beside the passes. Dropped (the term gives the lead up), it is
/// stopped: its stop flag set, `cancel` called (which reaches work the
/// thread started, even while the thread waits in a call), and the thread
/// waited for, at most [`DRAIN`].
pub(super) struct Running {
    name: String,
    stop: Arc<AtomicBool>,
    cancel: Box<dyn Fn() + Send>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    /// A handle with no thread, for term runtimes built in Fleet tests that
    /// drive `bridge_work`/`wait` directly.
    #[cfg(test)]
    pub(super) fn inert(name: &str) -> Self {
        Self {
            name: name.to_string(),
            stop: Arc::new(AtomicBool::new(false)),
            cancel: Box::new(|| {}),
            thread: None,
        }
    }

    /// Stop it and wait, at most `bound`, for its thread to end. True when
    /// it ended (or had ended, or was already left); false when it is still
    /// in a call: said once, and the thread left to the process's exit, so
    /// no later stop (the drop) waits for it again.
    fn stop_within(&mut self, bound: Duration) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        (self.cancel)();
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let until = Instant::now() + bound;
        while !thread.is_finished() {
            if Instant::now() >= until {
                eprintln!(
                    "spawn loop: {}: still in a call after {} ms; left to the exit",
                    self.name,
                    bound.as_millis()
                );
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.join().is_err() {
            eprintln!("spawn loop: {}: its thread panicked", self.name);
        }
        true
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Said by `stop_within` when the thread is left.
        let _ = self.stop_within(DRAIN);
    }
}

/// Wait `pause`, or less once `stop` is set or `wake` is signalled (a
/// reload moved the disk thresholds). True when stopped.
fn wait_or_wake(pause: Duration, stop: &AtomicBool, wake: Option<&AtomicBool>) -> bool {
    let until = Instant::now() + pause;
    loop {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(wake) = wake
            && wake.swap(false, Ordering::SeqCst)
        {
            return false;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
}

/// Run `work` on a thread named `name`, beside the loop's passes, until the
/// [`Running`] it returns is stopped: a pass once an `interval` over a
/// connection [`Beside::open`] makes, each line printed for the loop's log.
/// A pass that lost its connection (or a connection that cannot be opened)
/// is said, and the connection opened again after a pause that grows to
/// [`MAX_OUTAGE_INTERVALS`] intervals. A `wake` flag cuts the between-pass
/// wait short (a disk-threshold reload). Stopped, it calls
/// [`Beside::finish`]. Returns once the thread runs: nothing `work` waits
/// for holds up the caller.
fn beside<B: Beside>(
    name: &str,
    interval: Duration,
    mut work: B,
    cancel: Box<dyn Fn() + Send>,
    wake: Option<Arc<AtomicBool>>,
) -> Result<Running, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let label = name.to_string();
    let thread = std::thread::Builder::new()
        .name(label.clone())
        .spawn(move || {
            let mut store: Option<B::Store> = None;
            let mut failures = 0_u32;
            while !stopped.load(Ordering::SeqCst) {
                if store.is_none() {
                    match work.open() {
                        Ok(opened) => store = Some(opened),
                        Err(error) => eprintln!("spawn loop: {label}: {error}"),
                    }
                }
                // A stop that landed while the store was opening (or while
                // the previous pass ran) skips this pass before any work: a
                // retired term's thread must not start a recording pass after
                // its term was dropped.
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let lost = match &store {
                    Some(opened) => {
                        let passed = work.pass(opened);
                        for line in &passed.lines {
                            println!("{line}");
                        }
                        if let Some(error) = &passed.lost {
                            eprintln!("spawn loop: {label}: {error}; opening a new connection");
                        }
                        passed.lost.is_some()
                    }
                    None => true,
                };
                if lost {
                    store = None;
                    failures = failures.saturating_add(1);
                } else {
                    failures = 0;
                }
                let pause = backoff(interval, failures.min(MAX_OUTAGE_INTERVALS));
                if wait_or_wake(pause, &stopped, wake.as_deref()) {
                    break;
                }
            }
            work.finish(DRAIN);
        })
        .map_err(|error| format!("start the {name} thread: {error}"))?;
    Ok(Running {
        name: name.to_string(),
        stop,
        cancel,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests;
