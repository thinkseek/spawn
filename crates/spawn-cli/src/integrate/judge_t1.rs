//! Bounded parallel T1 mechanical judging.
//!
//! Each batch runs at most `concurrency` checks. Every result carries its
//! input index, so completion order never changes output order. A check that
//! exceeds its own budget, or any check still unfinished when the batch
//! deadline expires, fails closed as a timeout rather than being omitted or
//! treated as a pass.
//!
//! As with [`crate::remote_redispatch::effect_pool`], arbitrary judge
//! closures cannot be killed safely. A running closure is allowed to return
//! (and its late result is discarded); queued work is cancelled once the
//! batch deadline has passed. [`T1JudgePool::evaluate`] never joins that
//! running closure after the batch budget expires.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Default per-check judging budget.
pub(crate) const DEFAULT_CHECK_BUDGET: Duration = Duration::from_secs(30);
/// Default whole-batch judging budget.
pub(crate) const DEFAULT_BATCH_BUDGET: Duration = Duration::from_mins(2);

/// The two wall-clock budgets for one batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JudgeLimits {
    /// Budget measured from when a worker starts one check.
    pub per_check: Duration,
    /// Budget for the batch as a whole, including queue time.
    pub batch: Duration,
}

impl JudgeLimits {
    /// Create a limit pair.
    pub(crate) fn new(per_check: Duration, batch: Duration) -> Self {
        Self { per_check, batch }
    }
}

impl Default for JudgeLimits {
    fn default() -> Self {
        Self::new(DEFAULT_CHECK_BUDGET, DEFAULT_BATCH_BUDGET)
    }
}

/// The fail-closed verdict for one input check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum T1Verdict {
    /// The judge returned a successful result within both budgets.
    Passed,
    /// The judge returned an error or panicked within its budget.
    Failed {
        /// The judge's error text.
        reason: String,
    },
    /// The per-check budget expired before a passing outcome was recorded.
    /// This remains a timeout if the judge's eventual return value was `Ok`.
    TimedOut {
        /// The exceeded per-check budget.
        budget: Duration,
    },
    /// The batch deadline expired before this check produced an outcome.
    BatchTimedOut {
        /// The exceeded whole-batch budget.
        budget: Duration,
    },
}

impl T1Verdict {
    /// Whether this is either the per-check or batch timeout state.
    pub(crate) fn is_timeout(&self) -> bool {
        matches!(self, Self::TimedOut { .. } | Self::BatchTimedOut { .. })
    }

    /// Whether this check passed.
    pub(crate) fn is_pass(&self) -> bool {
        matches!(self, Self::Passed)
    }
}

impl fmt::Display for T1Verdict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Passed => formatter.write_str("passed"),
            Self::Failed { reason } => write!(formatter, "failed: {reason}"),
            Self::TimedOut { budget } => {
                write!(formatter, "check timed out after {} ms", budget.as_millis())
            }
            Self::BatchTimedOut { budget } => {
                write!(formatter, "batch timed out after {} ms", budget.as_millis())
            }
        }
    }
}

/// One input's verdict and its original zero-based position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct T1CheckOutcome {
    /// The input index; outputs are sorted by this field.
    pub index: usize,
    /// The judge verdict.
    pub verdict: T1Verdict,
    /// Wall-clock time until this outcome was recorded. For batch-timeout
    /// placeholders this is the time the batch collector waited.
    pub elapsed: Duration,
}

impl T1CheckOutcome {
    /// Whether this outcome passed.
    pub(crate) fn passed(&self) -> bool {
        self.verdict.is_pass()
    }

    /// Whether this outcome failed for any reason, including timeout.
    pub(crate) fn failed_closed(&self) -> bool {
        !self.verdict.is_pass()
    }

    /// Whether this outcome is a timeout.
    pub(crate) fn is_timeout(&self) -> bool {
        self.verdict.is_timeout()
    }
}

/// Converts a judge's ordinary return value into a T1 verdict.
pub(crate) trait IntoT1Verdict {
    /// Perform the conversion.
    fn into_t1_verdict(self) -> T1Verdict;
}

impl IntoT1Verdict for bool {
    fn into_t1_verdict(self) -> T1Verdict {
        if self {
            T1Verdict::Passed
        } else {
            T1Verdict::Failed {
                reason: "the judge returned false".to_string(),
            }
        }
    }
}

impl IntoT1Verdict for () {
    fn into_t1_verdict(self) -> T1Verdict {
        T1Verdict::Passed
    }
}

impl<T: IntoT1Verdict, E: fmt::Display> IntoT1Verdict for Result<T, E> {
    fn into_t1_verdict(self) -> T1Verdict {
        match self {
            Ok(value) => value.into_t1_verdict(),
            Err(error) => T1Verdict::Failed {
                reason: error.to_string(),
            },
        }
    }
}

impl IntoT1Verdict for T1Verdict {
    fn into_t1_verdict(self) -> T1Verdict {
        self
    }
}

/// Shared concurrency budget across all evaluations of a [`T1JudgePool`]. A
/// stalled worker stays charged against `limit` until its thread exits, so
/// repeated batch timeouts cannot multiply running judge threads.
struct WorkerPermits {
    limit: usize,
    in_use: Mutex<usize>,
    released: Condvar,
}

impl WorkerPermits {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            in_use: Mutex::new(0),
            released: Condvar::new(),
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<PermitGuard> {
        let mut in_use = lock(&self.in_use);
        if *in_use < self.limit {
            *in_use += 1;
            Some(PermitGuard {
                permits: Arc::clone(self),
            })
        } else {
            None
        }
    }

    fn acquire_until(self: &Arc<Self>, deadline: Instant) -> Option<PermitGuard> {
        let mut in_use = lock(&self.in_use);
        loop {
            if *in_use < self.limit {
                *in_use += 1;
                return Some(PermitGuard {
                    permits: Arc::clone(self),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, timeout_result) = self
                .released
                .wait_timeout(in_use, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            in_use = guard;
            if timeout_result.timed_out() && *in_use >= self.limit {
                return None;
            }
        }
    }

    fn active(&self) -> usize {
        *lock(&self.in_use)
    }
}

struct PermitGuard {
    permits: Arc<WorkerPermits>,
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        let mut in_use = lock(&self.permits.in_use);
        *in_use = in_use.saturating_sub(1);
        self.permits.released.notify_all();
    }
}

/// A bounded-concurrency T1 judge whose worker slots are shared across every
/// evaluation on this pool so timed-out workers stay charged against
/// `concurrency` until they exit.
pub(crate) struct T1JudgePool {
    concurrency: usize,
    limits: JudgeLimits,
    permits: Arc<WorkerPermits>,
}

impl T1JudgePool {
    /// Create a pool with at least one worker and the default budgets.
    pub(crate) fn new(concurrency: usize) -> Self {
        assert!(concurrency > 0, "T1 judging needs at least one worker");
        Self {
            concurrency,
            limits: JudgeLimits::default(),
            permits: Arc::new(WorkerPermits::new(concurrency)),
        }
    }

    /// Replace the per-check and batch budgets.
    pub(crate) fn with_limits(mut self, limits: JudgeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Number of judge worker threads currently running across evaluations of
    /// this pool, including any still finishing after a timeout.
    #[allow(dead_code)] // Exposed for controller diagnostics and concurrency tests.
    pub(crate) fn active_workers(&self) -> usize {
        self.permits.active()
    }

    /// Evaluate `checks`, returning exactly one outcome per input in input
    /// order. The function returns by the batch budget even if a judge call
    /// is still running.
    pub(crate) fn evaluate<I, T, F, R>(&self, checks: I, judge: F) -> Vec<T1CheckOutcome>
    where
        I: IntoIterator<Item = T>,
        T: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static,
        R: IntoT1Verdict,
    {
        evaluate_with_limits(
            checks.into_iter().collect::<Vec<_>>(),
            self.concurrency,
            self.limits,
            &self.permits,
            judge,
        )
    }
}

/// Convenience seam for one batch with explicit concurrency and budgets.
pub(crate) fn evaluate_batch<T, F, R>(
    checks: Vec<T>,
    concurrency: usize,
    per_check: Duration,
    batch: Duration,
    judge: F,
) -> Vec<T1CheckOutcome>
where
    T: Send + 'static,
    F: Fn(T) -> R + Send + Sync + 'static,
    R: IntoT1Verdict,
{
    T1JudgePool::new(concurrency)
        .with_limits(JudgeLimits::new(per_check, batch))
        .evaluate(checks, judge)
}

fn evaluate_with_limits<T, F, R>(
    checks: Vec<T>,
    concurrency: usize,
    limits: JudgeLimits,
    permits: &Arc<WorkerPermits>,
    judge: F,
) -> Vec<T1CheckOutcome>
where
    T: Send + 'static,
    F: Fn(T) -> R + Send + Sync + 'static,
    R: IntoT1Verdict,
{
    let count = checks.len();
    if count == 0 {
        return Vec::new();
    }
    let started = Instant::now();
    if limits.batch.is_zero() {
        return batch_timed_out_all(count, Duration::ZERO, limits.batch);
    }
    let batch_deadline = started + limits.batch;

    let target_workers = concurrency.min(count);
    let mut granted = Vec::with_capacity(target_workers);
    for _ in 0..target_workers {
        match permits.try_acquire() {
            Some(permit) => granted.push(permit),
            None => break,
        }
    }
    if granted.is_empty() {
        let Some(permit) = permits.acquire_until(batch_deadline) else {
            return batch_timed_out_all(count, started.elapsed(), limits.batch);
        };
        granted.push(permit);
        while granted.len() < target_workers {
            match permits.try_acquire() {
                Some(permit) => granted.push(permit),
                None => break,
            }
        }
    }

    let (jobs_sender, jobs_receiver) = mpsc::channel::<(usize, T)>();
    for (index, check) in checks.into_iter().enumerate() {
        // The unbounded submission is only setup for this batch, not the
        // controller's bounded effect queue. Workers apply the batch deadline
        // before taking each next job.
        let _ = jobs_sender.send((index, check));
    }
    drop(jobs_sender);
    let jobs_receiver = Arc::new(Mutex::new(jobs_receiver));
    let judge = Arc::new(judge);
    let cancelled = Arc::new(AtomicBool::new(false));
    let (results_sender, results_receiver) = mpsc::channel::<WorkerMessage>();

    for permit in granted {
        let jobs_receiver = Arc::clone(&jobs_receiver);
        let results_sender = results_sender.clone();
        let judge = Arc::clone(&judge);
        let cancelled = Arc::clone(&cancelled);
        thread::spawn(move || {
            let _permit = permit;
            worker_loop(
                &jobs_receiver,
                &results_sender,
                &judge,
                &cancelled,
                batch_deadline,
                limits.per_check,
                limits.batch,
            );
        });
    }
    drop(results_sender);

    let collected = collect_outcomes(
        &results_receiver,
        count,
        batch_deadline,
        limits.per_check,
        limits.batch,
    );
    let elapsed = started.elapsed();
    if collected.received < count {
        // Queued workers observe this before starting another check. A check
        // already inside `judge` cannot be cancelled, but its late result is
        // discarded because this function returns below and its shared permit
        // stays held until the closure exits.
        cancelled.store(true, Ordering::Release);
    }
    complete_outcomes(
        collected.outcomes,
        elapsed,
        limits.batch,
        batch_deadline,
        collected.worker_failed,
    )
}

fn batch_timed_out_all(count: usize, elapsed: Duration, budget: Duration) -> Vec<T1CheckOutcome> {
    (0..count)
        .map(|index| T1CheckOutcome {
            index,
            verdict: T1Verdict::BatchTimedOut { budget },
            elapsed,
        })
        .collect()
}

/// The collector's partially ordered results and final accounting.
struct Collected {
    outcomes: Vec<Option<T1CheckOutcome>>,
    received: usize,
    worker_failed: bool,
}

/// Collect worker events until every input has a verdict or a deadline ends
/// the batch. Timeouts are inserted in input slots, so late messages cannot
/// replace them or change output order.
fn collect_outcomes(
    results_receiver: &Receiver<WorkerMessage>,
    count: usize,
    batch_deadline: Instant,
    per_check: Duration,
    batch: Duration,
) -> Collected {
    let mut outcomes = (0..count).map(|_| None).collect::<Vec<_>>();
    let mut started_at = vec![None; count];
    let mut deadlines = BinaryHeap::<Reverse<(Instant, usize)>>::new();
    let mut received = 0;
    let mut worker_failed = false;
    while received < count {
        let now = Instant::now();
        received += expire_due_checks(&mut outcomes, &started_at, &mut deadlines, per_check, now);
        if received == count || now >= batch_deadline {
            break;
        }

        // Wake at the earlier of the batch deadline and the nearest running
        // check's budget. Finished checks leave stale heap entries, which are
        // skipped when they reach the top.
        let now = Instant::now();
        let batch_left = batch_deadline.saturating_duration_since(now);
        let check_left = deadlines.peek().map_or(batch_left, |entry| {
            let Reverse((deadline, _)) = *entry;
            deadline.saturating_duration_since(now)
        });
        let wait = batch_left.min(check_left);
        if wait.is_zero() {
            continue;
        }
        match results_receiver.recv_timeout(wait) {
            Ok(WorkerMessage::Started {
                index,
                started_at: started,
            }) => {
                if outcomes[index].is_none() && started_at[index].is_none() {
                    started_at[index] = Some(started);
                    deadlines.push(Reverse((started + per_check, index)));
                }
            }
            Ok(WorkerMessage::Finished {
                mut outcome,
                finished_at,
            }) => {
                let slot = &mut outcomes[outcome.index];
                if slot.is_none() {
                    // Enforce both deadlines against the worker's completion
                    // timestamp captured after `into_t1_verdict` so queued or
                    // boundary-race passes never bypass expiration.
                    if started_at[outcome.index]
                        .is_some_and(|started| finished_at > started + per_check)
                    {
                        outcome.verdict = T1Verdict::TimedOut { budget: per_check };
                    } else if finished_at >= batch_deadline {
                        outcome.verdict = T1Verdict::BatchTimedOut { budget: batch };
                    }
                    *slot = Some(outcome);
                    received += 1;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                worker_failed = true;
                break;
            }
        }
    }

    // Give a per-check deadline that expired at the same instant as the batch
    // deadline precedence over the coarser batch classification.
    received += expire_due_checks(
        &mut outcomes,
        &started_at,
        &mut deadlines,
        per_check,
        Instant::now(),
    );
    Collected {
        outcomes,
        received,
        worker_failed,
    }
}

/// Record per-check timeouts for running jobs whose deadlines have passed.
/// Late worker outcomes are ignored once the input's slot is occupied.
fn expire_due_checks(
    outcomes: &mut [Option<T1CheckOutcome>],
    started_at: &[Option<Instant>],
    deadlines: &mut BinaryHeap<Reverse<(Instant, usize)>>,
    per_check: Duration,
    now: Instant,
) -> usize {
    let mut expired = 0;
    while let Some(Reverse((deadline, index))) = deadlines.peek().copied() {
        if deadline > now {
            break;
        }
        deadlines.pop();
        if outcomes[index].is_some() {
            continue;
        }
        let started = started_at[index].unwrap_or(now);
        outcomes[index] = Some(T1CheckOutcome {
            index,
            verdict: T1Verdict::TimedOut { budget: per_check },
            elapsed: now.saturating_duration_since(started),
        });
        expired += 1;
    }
    expired
}

/// Fill every unreported input with a fail-closed verdict and restore input
/// order. A worker disconnect before the batch deadline is an error; missing
/// work at or after the deadline is a batch timeout.
fn complete_outcomes(
    mut outcomes: Vec<Option<T1CheckOutcome>>,
    elapsed: Duration,
    batch: Duration,
    batch_deadline: Instant,
    worker_failed: bool,
) -> Vec<T1CheckOutcome> {
    for (index, slot) in outcomes.iter_mut().enumerate() {
        if slot.is_none() {
            let verdict = if worker_failed && Instant::now() < batch_deadline {
                T1Verdict::Failed {
                    reason: "the T1 judge worker exited without a verdict".to_string(),
                }
            } else {
                T1Verdict::BatchTimedOut { budget: batch }
            };
            *slot = Some(T1CheckOutcome {
                index,
                verdict,
                elapsed,
            });
        }
    }

    outcomes
        .into_iter()
        .enumerate()
        .map(|(index, outcome)| {
            outcome.unwrap_or_else(|| T1CheckOutcome {
                index,
                verdict: T1Verdict::Failed {
                    reason: "missing T1 verdict".to_string(),
                },
                elapsed,
            })
        })
        .collect()
}

/// Worker-to-collector events. `Started` lets the collector enforce the
/// per-check wall clock even while the judge closure itself cannot be killed.
enum WorkerMessage {
    Started {
        index: usize,
        started_at: Instant,
    },
    Finished {
        outcome: T1CheckOutcome,
        finished_at: Instant,
    },
}

fn worker_loop<T, F, R>(
    jobs_receiver: &Arc<Mutex<Receiver<(usize, T)>>>,
    results_sender: &mpsc::Sender<WorkerMessage>,
    judge: &Arc<F>,
    cancelled: &Arc<AtomicBool>,
    batch_deadline: Instant,
    per_check: Duration,
    batch: Duration,
) where
    F: Fn(T) -> R + Send + Sync + 'static,
    R: IntoT1Verdict,
{
    loop {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= batch_deadline {
            break;
        }
        let job = {
            let receiver = lock(jobs_receiver);
            receiver.recv()
        };
        let Ok((index, check)) = job else {
            break;
        };
        if cancelled.load(Ordering::Acquire) || Instant::now() >= batch_deadline {
            break;
        }

        let started = Instant::now();
        if per_check.is_zero() {
            let outcome = T1CheckOutcome {
                index,
                verdict: T1Verdict::TimedOut { budget: per_check },
                elapsed: Duration::ZERO,
            };
            if results_sender
                .send(WorkerMessage::Finished {
                    outcome,
                    finished_at: started,
                })
                .is_err()
            {
                break;
            }
            continue;
        }

        if results_sender
            .send(WorkerMessage::Started {
                index,
                started_at: started,
            })
            .is_err()
        {
            break;
        }

        let caught = catch_unwind(AssertUnwindSafe(|| judge(check).into_t1_verdict()));
        let finished_at = Instant::now();
        let elapsed = finished_at.saturating_duration_since(started);
        let verdict = if finished_at > started + per_check {
            T1Verdict::TimedOut { budget: per_check }
        } else if finished_at >= batch_deadline {
            T1Verdict::BatchTimedOut { budget: batch }
        } else {
            match caught {
                Ok(verdict) => verdict,
                Err(_) => T1Verdict::Failed {
                    reason: "T1 judge panicked".to_string(),
                },
            }
        };
        if results_sender
            .send(WorkerMessage::Finished {
                outcome: T1CheckOutcome {
                    index,
                    verdict,
                    elapsed,
                },
                finished_at,
            })
            .is_err()
        {
            // The collector already returned at a deadline or after filling
            // every input.
            break;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn empty_batches_and_zero_batch_budgets_fail_closed() {
        let empty = evaluate_batch(
            Vec::<usize>::new(),
            2,
            Duration::from_secs(1),
            Duration::ZERO,
            |_| true,
        );
        assert!(empty.is_empty());

        let outcomes = evaluate_batch(
            vec![1, 2],
            2,
            Duration::from_secs(1),
            Duration::ZERO,
            |_| true,
        );
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(T1CheckOutcome::is_timeout));
        assert!(outcomes.iter().all(|outcome| outcome.index < 2));
    }

    #[test]
    fn results_follow_input_order_and_concurrency_is_capped() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let outcomes = evaluate_batch(
            (0..12).collect::<Vec<_>>(),
            3,
            Duration::from_secs(1),
            Duration::from_secs(3),
            {
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                move |index| {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(now, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(4));
                    active.fetch_sub(1, Ordering::SeqCst);
                    index % 4 != 3
                }
            },
        );
        assert_eq!(outcomes.len(), 12);
        for (index, outcome) in outcomes.iter().enumerate() {
            assert_eq!(outcome.index, index);
            assert_eq!(
                outcome.verdict,
                if index % 4 == 3 {
                    T1Verdict::Failed {
                        reason: "the judge returned false".to_string(),
                    }
                } else {
                    T1Verdict::Passed
                }
            );
        }
        assert!(maximum.load(Ordering::SeqCst) <= 3);
        assert!(maximum.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn per_check_deadline_returns_while_the_judge_is_still_running() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let outcomes = evaluate_batch(
            vec!["slow"],
            1,
            Duration::from_millis(5),
            Duration::from_secs(2),
            move |_| {
                let _ = release_rx.lock().unwrap().recv();
                true
            },
        );
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(
            outcomes[0].verdict,
            T1Verdict::TimedOut { budget } if budget == Duration::from_millis(5)
        ));
        assert!(!outcomes[0].passed());
        // Let the detached judge return; its late result is discarded by the
        // collector that already recorded the per-check timeout.
        release_tx.send(()).unwrap();
    }

    #[test]
    fn batch_deadline_returns_unfinished_inputs_in_order_without_joining() {
        let started = Instant::now();
        let outcomes = evaluate_batch(
            vec![0, 1, 2, 3],
            1,
            Duration::from_secs(2),
            Duration::from_millis(20),
            |index| {
                if index == 0 {
                    thread::sleep(Duration::from_millis(500));
                }
                true
            },
        );
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(outcomes.len(), 4);
        for (index, outcome) in outcomes.iter().enumerate() {
            assert_eq!(outcome.index, index);
            assert!(matches!(outcome.verdict, T1Verdict::BatchTimedOut { .. }));
        }
    }

    #[test]
    fn panic_and_errors_are_failed_never_passed() {
        let outcomes = evaluate_batch(
            vec![0, 1],
            2,
            Duration::from_secs(1),
            Duration::from_secs(2),
            |index| {
                assert!(index != 0, "test judge panic");
                Err::<(), _>("bad check")
            },
        );
        assert!(outcomes.iter().all(T1CheckOutcome::failed_closed));
        assert!(outcomes.iter().any(|outcome| matches!(
            &outcome.verdict,
            T1Verdict::Failed { reason } if reason == "T1 judge panicked"
        )));
        assert!(outcomes.iter().any(|outcome| matches!(
            &outcome.verdict,
            T1Verdict::Failed { reason } if reason == "bad check"
        )));
    }

    #[test]
    fn result_ok_false_fails_closed() {
        let outcomes = evaluate_batch(
            vec![false, true],
            2,
            Duration::from_secs(1),
            Duration::from_secs(2),
            Ok::<bool, &str>,
        );
        assert!(matches!(
            &outcomes[0].verdict,
            T1Verdict::Failed { reason } if reason == "the judge returned false"
        ));
        assert_eq!(outcomes[1].verdict, T1Verdict::Passed);
    }

    #[test]
    fn late_verdict_after_batch_deadline_or_slow_conversion_never_passes() {
        struct SlowConvert(Duration);
        impl IntoT1Verdict for SlowConvert {
            fn into_t1_verdict(self) -> T1Verdict {
                thread::sleep(self.0);
                T1Verdict::Passed
            }
        }

        let outcomes = evaluate_batch(
            vec![0],
            1,
            Duration::from_millis(500),
            Duration::from_millis(20),
            |_| SlowConvert(Duration::from_millis(40)),
        );
        assert!(matches!(
            outcomes[0].verdict,
            T1Verdict::BatchTimedOut { .. } | T1Verdict::TimedOut { .. }
        ));
        assert!(!outcomes[0].passed());
    }

    #[test]
    fn repeated_timeouts_stay_within_shared_concurrency_limit() {
        let pool = T1JudgePool::new(1).with_limits(JudgeLimits::new(
            Duration::from_millis(15),
            Duration::from_millis(20),
        ));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));

        let outcomes_1 = pool.evaluate(vec![0], {
            let active = Arc::clone(&active);
            let max_concurrent = Arc::clone(&max_concurrent);
            let release_rx = Arc::clone(&release_rx);
            move |_| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_concurrent.fetch_max(now, Ordering::SeqCst);
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                active.fetch_sub(1, Ordering::SeqCst);
                true
            }
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(outcomes_1[0].is_timeout());
        assert_eq!(pool.active_workers(), 1);

        let second_ran = Arc::new(AtomicBool::new(false));
        let outcomes_2 = pool.evaluate(vec![1], {
            let active = Arc::clone(&active);
            let max_concurrent = Arc::clone(&max_concurrent);
            let second_ran = Arc::clone(&second_ran);
            move |_| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_concurrent.fetch_max(now, Ordering::SeqCst);
                second_ran.store(true, Ordering::SeqCst);
                active.fetch_sub(1, Ordering::SeqCst);
                true
            }
        });
        assert!(matches!(
            outcomes_2[0].verdict,
            T1Verdict::BatchTimedOut { .. }
        ));
        assert!(!second_ran.load(Ordering::SeqCst));
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);

        release_tx.send(()).unwrap();
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while pool.active_workers() > 0 && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pool.active_workers(), 0);
        let outcomes_3 = pool.evaluate(vec![2], |_| true);
        assert_eq!(outcomes_3[0].verdict, T1Verdict::Passed);
    }
}
