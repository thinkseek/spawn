//! Bounded, non-blocking background effects for the thin controller.
//!
//! The integrator tick must never wait for a remote dispatch or mirror
//! refresh. [`EffectPool`] has a fixed number of workers and a bounded queue;
//! [`EffectPool::try_submit`] only takes a short mutex and tries a bounded
//! channel send, while [`EffectPool::drain_completed`] never waits.
//!
//! A key is in flight from successful submission until its effect returns.
//! Submitting the same key again is rejected instead of running two copies.
//! Deadlines are wall-clock *reporting* budgets: arbitrary Rust closures
//! cannot be killed safely. An effect that returns after its deadline yields
//! [`EffectOutcome::TimedOut`], whether it returned `Ok` or `Err`.

use std::collections::HashSet;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The default reporting deadline for a controller effect.
pub(crate) const DEFAULT_EFFECT_DEADLINE: Duration = Duration::from_mins(1);

/// Maximum wait in [`EffectPool::drop`] for running workers before detaching
/// any stalled worker instead of blocking controller shutdown forever.
const DEFAULT_DROP_TIMEOUT: Duration = Duration::from_millis(500);

/// Identifies one effect while it is queued or running. The canonical string
/// form keeps dispatch, mirror and future Phase-3A effects in one dedup set.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct EffectKey(String);

impl EffectKey {
    /// Build a key from its canonical representation.
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The key's canonical string.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// A remote revision dispatch for `(task, revision)`.
    pub(crate) fn redispatch(task_id: i64, revisions: i32) -> Self {
        Self(format!("redispatch:{task_id}:{revisions}"))
    }

    /// A bounded mirror refresh for `mirror`.
    pub(crate) fn mirror(mirror: &Path) -> Self {
        Self(format!("mirror:{}", mirror.display()))
    }
}

impl fmt::Display for EffectKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<String> for EffectKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for EffectKey {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<&String> for EffectKey {
    fn from(value: &String) -> Self {
        Self(value.clone())
    }
}

impl From<(i64, i32)> for EffectKey {
    fn from((task_id, revisions): (i64, i32)) -> Self {
        Self::redispatch(task_id, revisions)
    }
}

impl PartialEq<str> for EffectKey {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for EffectKey {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// Converts the ordinary return shapes of controller effects into one
/// result type. `()` means success; any `Result<T, E>` succeeds on `Ok` and
/// records `E`'s display text on `Err`.
pub(crate) trait IntoEffectResult {
    /// Perform the conversion.
    fn into_effect_result(self) -> Result<(), String>;
}

impl IntoEffectResult for () {
    fn into_effect_result(self) -> Result<(), String> {
        Ok(())
    }
}

impl<T, E: fmt::Display> IntoEffectResult for Result<T, E> {
    fn into_effect_result(self) -> Result<(), String> {
        self.map(|_| ()).map_err(|error| error.to_string())
    }
}

/// Why an effect was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmitError {
    /// The same key is already queued or running.
    Duplicate,
    /// The bounded queue has no free slot.
    QueueFull,
    /// Every worker has exited; no further job can run.
    Closed,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => formatter.write_str("an effect with this key is already in flight"),
            Self::QueueFull => formatter.write_str("the effect queue is full"),
            Self::Closed => formatter.write_str("the effect pool is closed"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// A completed effect, including its wall-clock duration and deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EffectOutcome {
    /// The effect returned `Ok` within its deadline.
    Completed {
        /// The submitted key.
        key: EffectKey,
        /// Wall-clock time from worker start to return.
        elapsed: Duration,
        /// The submitted reporting budget.
        deadline: Duration,
    },
    /// The effect returned `Err` within its deadline.
    Failed {
        /// The submitted key.
        key: EffectKey,
        /// The already formatted error.
        error: String,
        /// Wall-clock time from worker start to return.
        elapsed: Duration,
        /// The submitted reporting budget.
        deadline: Duration,
    },
    /// The effect exceeded its reporting budget. This is fail-closed even if
    /// the closure subsequently returned `Ok`; it was not forcibly stopped.
    TimedOut {
        /// The submitted key.
        key: EffectKey,
        /// Wall-clock time from worker start to return.
        elapsed: Duration,
        /// The exceeded budget.
        deadline: Duration,
    },
}

impl EffectOutcome {
    /// The key whose effect finished.
    pub(crate) fn key(&self) -> &EffectKey {
        match self {
            Self::Completed { key, .. } | Self::Failed { key, .. } | Self::TimedOut { key, .. } => {
                key
            }
        }
    }

    /// Wall-clock duration reported by the worker.
    pub(crate) fn elapsed(&self) -> Duration {
        match self {
            Self::Completed { elapsed, .. }
            | Self::Failed { elapsed, .. }
            | Self::TimedOut { elapsed, .. } => *elapsed,
        }
    }

    /// The effect's submitted deadline.
    pub(crate) fn deadline(&self) -> Duration {
        match self {
            Self::Completed { deadline, .. }
            | Self::Failed { deadline, .. }
            | Self::TimedOut { deadline, .. } => *deadline,
        }
    }

    /// Whether this outcome is the fail-closed timeout variant.
    pub(crate) fn is_timed_out(&self) -> bool {
        matches!(self, Self::TimedOut { .. })
    }

    /// Whether this outcome is an ordinary success within budget.
    pub(crate) fn succeeded(&self) -> bool {
        matches!(self, Self::Completed { .. })
    }
}

struct Job {
    key: EffectKey,
    deadline: Duration,
    effect: Box<dyn FnOnce() -> Result<(), String> + Send + 'static>,
}

struct Shared {
    in_flight: Mutex<HashSet<EffectKey>>,
    shutdown: AtomicBool,
    finished_workers: Mutex<usize>,
    finished_cv: Condvar,
}

/// A fixed-size worker pool with a bounded submission queue.
pub(crate) struct EffectPool {
    jobs: Option<SyncSender<Job>>,
    outcomes: Mutex<Receiver<EffectOutcome>>,
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    worker_count: usize,
    queue_capacity: usize,
    drop_timeout: Duration,
}

impl EffectPool {
    /// Create a pool with `worker_count` workers and room for
    /// `queue_capacity` waiting jobs. Both must be non-zero.
    pub(crate) fn new(worker_count: usize, queue_capacity: usize) -> Self {
        assert!(worker_count > 0, "an effect pool needs at least one worker");
        assert!(
            queue_capacity > 0,
            "an effect queue needs at least one slot"
        );
        let (jobs, receiver) = mpsc::sync_channel(queue_capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let (outcome_sender, outcome_receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            in_flight: Mutex::new(HashSet::new()),
            shutdown: AtomicBool::new(false),
            finished_workers: Mutex::new(0),
            finished_cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let jobs = Arc::clone(&receiver);
            let outcomes = outcome_sender.clone();
            let shared = Arc::clone(&shared);
            workers.push(thread::spawn(move || {
                worker_loop(&jobs, &outcomes, &shared);
            }));
        }
        drop(outcome_sender);
        Self {
            jobs: Some(jobs),
            outcomes: Mutex::new(outcome_receiver),
            shared,
            workers,
            worker_count,
            queue_capacity,
            drop_timeout: DEFAULT_DROP_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_drop_timeout(mut self, timeout: Duration) -> Self {
        self.drop_timeout = timeout;
        self
    }

    /// The configured worker count.
    pub(crate) fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// The configured queue capacity (running jobs do not consume it).
    pub(crate) fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    /// Whether `key` is currently queued or running.
    pub(crate) fn is_in_flight(&self, key: &EffectKey) -> bool {
        lock(&self.shared.in_flight).contains(key)
    }

    /// Try to submit an effect with the default reporting deadline without
    /// waiting for queue space.
    #[allow(dead_code)] // Phase 3A's simpler fire-and-forget effects use this seam.
    pub(crate) fn try_submit_default<K, F, R>(&self, key: K, effect: F) -> Result<(), SubmitError>
    where
        K: Into<EffectKey>,
        F: FnOnce() -> R + Send + 'static,
        R: IntoEffectResult + 'static,
    {
        self.try_submit(key, DEFAULT_EFFECT_DEADLINE, effect)
    }

    /// Try to submit an effect, returning immediately on duplication or a
    /// full queue. `deadline` starts when a worker begins running the effect.
    pub(crate) fn try_submit<K, F, R>(
        &self,
        key: K,
        deadline: Duration,
        effect: F,
    ) -> Result<(), SubmitError>
    where
        K: Into<EffectKey>,
        F: FnOnce() -> R + Send + 'static,
        R: IntoEffectResult + 'static,
    {
        let key = key.into();
        let mut in_flight = lock(&self.shared.in_flight);
        if in_flight.contains(&key) {
            return Err(SubmitError::Duplicate);
        }
        if !in_flight.insert(key.clone()) {
            return Err(SubmitError::Duplicate);
        }
        let Some(jobs) = &self.jobs else {
            in_flight.remove(&key);
            return Err(SubmitError::Closed);
        };
        let job = Job {
            key: key.clone(),
            deadline,
            effect: Box::new(move || effect().into_effect_result()),
        };
        match jobs.try_send(job) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                in_flight.remove(&key);
                Err(SubmitError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                in_flight.remove(&key);
                Err(SubmitError::Closed)
            }
        }
    }

    /// Drain every outcome currently available without blocking. Outcomes
    /// arrive in completion order, not submission order.
    pub(crate) fn drain_completed(&self) -> Vec<EffectOutcome> {
        let receiver = lock(&self.outcomes);
        receiver.try_iter().collect()
    }

    /// Drain at most `limit` currently available outcomes without blocking.
    #[allow(dead_code)] // Bounded log/reconcile batches in Phase 3A use this cap.
    pub(crate) fn drain_completed_up_to(&self, limit: usize) -> Vec<EffectOutcome> {
        if limit == 0 {
            return Vec::new();
        }
        let receiver = lock(&self.outcomes);
        receiver.try_iter().take(limit).collect()
    }
}

impl Default for EffectPool {
    fn default() -> Self {
        Self::new(2, 64)
    }
}

impl fmt::Debug for EffectPool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EffectPool")
            .field("workers", &self.worker_count)
            .field("queue_capacity", &self.queue_capacity)
            .field("in_flight", &lock(&self.shared.in_flight).len())
            .finish_non_exhaustive()
    }
}

impl Drop for EffectPool {
    fn drop(&mut self) {
        // Closing the sender lets workers finish queued short jobs and exit,
        // bounded by `drop_timeout` so a stalled worker can never hang
        // controller shutdown indefinitely.
        drop(self.jobs.take());
        let deadline = Instant::now() + self.drop_timeout;
        let mut finished = lock(&self.shared.finished_workers);
        while *finished < self.worker_count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, timeout_result) = self
                .shared
                .finished_cv
                .wait_timeout(finished, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            finished = guard;
            if timeout_result.timed_out() {
                break;
            }
        }
        let all_finished = *finished >= self.worker_count;
        drop(finished);
        if !all_finished {
            self.shared.shutdown.store(true, Ordering::Release);
        }
        for worker in self.workers.drain(..) {
            if all_finished || worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Signals worker exit to [`EffectPool::drop`] even when unwinding.
struct WorkerExit<'a>(&'a Shared);

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        let mut finished = lock(&self.0.finished_workers);
        *finished += 1;
        self.0.finished_cv.notify_all();
    }
}

fn worker_loop(
    jobs: &Arc<Mutex<Receiver<Job>>>,
    outcomes: &mpsc::Sender<EffectOutcome>,
    shared: &Arc<Shared>,
) {
    let _exit = WorkerExit(shared);
    loop {
        let job = {
            let receiver = lock(jobs);
            receiver.recv()
        };
        let Ok(job) = job else {
            break;
        };
        if shared.shutdown.load(Ordering::Acquire) {
            lock(&shared.in_flight).remove(&job.key);
            break;
        }
        let started = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(job.effect))
            .map_err(|_| "effect panicked".to_string())
            .and_then(|result| result);
        let elapsed = started.elapsed();
        let timed_out = job.deadline.is_zero() || elapsed > job.deadline;
        let outcome = if timed_out {
            EffectOutcome::TimedOut {
                key: job.key.clone(),
                elapsed,
                deadline: job.deadline,
            }
        } else {
            match result {
                Ok(()) => EffectOutcome::Completed {
                    key: job.key.clone(),
                    elapsed,
                    deadline: job.deadline,
                },
                Err(error) => EffectOutcome::Failed {
                    key: job.key.clone(),
                    error,
                    elapsed,
                    deadline: job.deadline,
                },
            }
        };
        lock(&shared.in_flight).remove(&job.key);
        // The receiver belongs to the pool. If it is going away, the outcome
        // is irrelevant; the worker still exits normally.
        let _ = outcomes.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn collect(pool: &EffectPool, expected: usize) -> Vec<EffectOutcome> {
        let mut all = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while all.len() < expected && Instant::now() < deadline {
            all.extend(pool.drain_completed());
            if all.len() < expected {
                thread::sleep(Duration::from_millis(5));
            }
        }
        all.extend(pool.drain_completed());
        assert_eq!(all.len(), expected, "missing outcomes: {all:?}");
        all
    }

    #[test]
    fn duplicate_keys_are_rejected_until_completion() {
        let pool = EffectPool::new(1, 2);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        pool.try_submit("task:1", Duration::from_secs(2), move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
        .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            pool.try_submit("task:1", Duration::from_secs(2), || ()),
            Err(SubmitError::Duplicate)
        );
        release_tx.send(()).unwrap();
        let outcomes = collect(&pool, 1);
        assert!(outcomes[0].succeeded());
        pool.try_submit("task:1", Duration::from_secs(2), || ())
            .unwrap();
        assert_eq!(collect(&pool, 1)[0].key(), &EffectKey::from("task:1"));
    }

    #[test]
    fn bounded_queue_exerts_backpressure_without_waiting() {
        let pool = EffectPool::new(1, 1);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        pool.try_submit("running", Duration::from_secs(2), move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
        .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        pool.try_submit("queued", Duration::from_secs(2), || ())
            .unwrap();
        let started = Instant::now();
        assert_eq!(
            pool.try_submit("overflow", Duration::from_secs(2), || ()),
            Err(SubmitError::QueueFull)
        );
        assert!(started.elapsed() < Duration::from_millis(15));
        release_tx.send(()).unwrap();
        let outcomes = collect(&pool, 2);
        let mut keys = outcomes
            .iter()
            .map(|outcome| outcome.key().as_str())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(keys, ["queued", "running"]);
    }

    #[test]
    fn submission_is_non_blocking_while_an_effect_sleeps() {
        let pool = EffectPool::new(1, 4);
        pool.try_submit("sleep", Duration::from_secs(2), || {
            thread::sleep(Duration::from_millis(120));
        })
        .unwrap();
        // Give the worker enough time to take the first job, but not enough
        // to finish it. Submission must not wait for that sleep.
        thread::sleep(Duration::from_millis(10));
        let started = Instant::now();
        pool.try_submit("queued", Duration::from_secs(2), || ())
            .unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(15), "{elapsed:?}");
        assert_eq!(collect(&pool, 2).len(), 2);
    }

    #[test]
    fn completion_draining_reports_failure_and_deadline() {
        let pool = EffectPool::new(2, 4);
        pool.try_submit("ok", Duration::from_secs(1), || Ok::<(), String>(()))
            .unwrap();
        pool.try_submit("err", Duration::from_secs(1), || {
            Err::<(), String>("boom".to_string())
        })
        .unwrap();
        pool.try_submit("slow", Duration::from_millis(1), || {
            thread::sleep(Duration::from_millis(20));
            Ok::<(), String>(())
        })
        .unwrap();
        let outcomes = collect(&pool, 3);
        assert!(outcomes.iter().any(EffectOutcome::succeeded));
        assert!(outcomes.iter().any(|outcome| matches!(
            outcome,
            EffectOutcome::Failed { error, .. } if error == "boom"
        )));
        let slow = outcomes
            .iter()
            .find(|outcome| outcome.key().as_str() == "slow")
            .unwrap();
        assert!(slow.is_timed_out());
        assert_eq!(slow.deadline(), Duration::from_millis(1));
        assert!(!pool.is_in_flight(&EffectKey::from("slow")));
        assert!(pool.drain_completed().is_empty());
    }

    #[test]
    fn panic_is_an_error_and_does_not_kill_the_worker() {
        let pool = EffectPool::new(1, 2);
        pool.try_submit("panic", Duration::from_secs(1), || -> () {
            panic!("test effect panic");
        })
        .unwrap();
        pool.try_submit("after", Duration::from_secs(1), || ())
            .unwrap();
        let outcomes = collect(&pool, 2);
        assert!(outcomes.iter().any(|outcome| matches!(
            outcome,
            EffectOutcome::Failed { error, .. } if error == "effect panicked"
        )));
        assert!(outcomes.iter().any(EffectOutcome::succeeded));
    }

    #[test]
    fn drop_joins_workers_and_finishes_accepted_effects() {
        let runs = Arc::new(AtomicUsize::new(0));
        let pool = EffectPool::new(1, 3);
        for index in 0..3 {
            let runs = Arc::clone(&runs);
            pool.try_submit(
                format!("effect:{index}"),
                Duration::from_secs(1),
                move || {
                    runs.fetch_add(1, Ordering::SeqCst);
                },
            )
            .unwrap();
        }
        drop(pool);
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn drop_does_not_hang_on_stalled_worker() {
        let pool = EffectPool::new(1, 2).with_drop_timeout(Duration::from_millis(30));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        pool.try_submit("stalled", Duration::from_secs(5), move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
        .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let queued_ran = Arc::new(AtomicUsize::new(0));
        let queued_ran_flag = Arc::clone(&queued_ran);
        pool.try_submit("queued", Duration::from_secs(5), move || {
            queued_ran_flag.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        let drop_started = Instant::now();
        drop(pool);
        assert!(
            drop_started.elapsed() < Duration::from_millis(500),
            "drop hung on stalled worker: {:?}",
            drop_started.elapsed()
        );
        let _ = release_tx.send(());
        thread::sleep(Duration::from_millis(20));
        assert_eq!(queued_ran.load(Ordering::SeqCst), 0);
    }
}
