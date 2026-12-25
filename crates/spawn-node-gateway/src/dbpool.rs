//! Bounded synchronous PostgreSQL connection pool shared across gateway workers.
//!
//! The pool is generic over the stored connection type (`S`, default
//! [`PostgresStore`]) so the acquire/retry state machine can be unit-tested with
//! a fake connector without a live PostgreSQL server.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use spawn_postgres::PostgresStore;

/// Default maximum live PostgreSQL connections (`SPAWN_NODE_GATEWAY_DB_POOL`).
pub const DEFAULT_DB_POOL: usize = 6;
/// Default maximum wait for a free connection before returning a busy error
/// (`SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS`). Kept at the historical 5 s default.
pub const DEFAULT_DB_ACQUIRE_MS: u64 = 5_000;
/// Extra acquire attempts after the first busy timeout (so a heartbeat is not
/// refused the instant the pool is saturated by a slow dump window).
pub const DEFAULT_ACQUIRE_RETRIES: u32 = 2;
/// Extra connector-establishment attempts after the first failure.
///
/// A blackholed/slow connect inside the dump+restart window fails at the
/// connector's own 5 s `connect_timeout`; the failure is not busy-prefixed, so
/// it used to answer `503 connector_error` immediately at +5 s. One bounded
/// retry after a jittered backoff lets the same heartbeat succeed once the
/// database accepts connections again.
pub const DEFAULT_CONNECTOR_RETRIES: u32 = 2;
/// Default total wall-clock budget for one request's bounded acquisition:
/// saturation waits, connector attempts, and jittered backoffs share this
/// deadline. Each underlying wait keeps its own timeout (5 s acquire/connect,
/// 15 s cold-connect settle); the budget bounds retry scheduling rather than
/// interrupting an in-flight attempt.
pub const DEFAULT_ACQUIRE_BUDGET: Duration = Duration::from_secs(15);
/// Base delay for the first busy-retry backoff; each subsequent retry doubles
/// the span up to [`RETRY_BACKOFF_CAP`], with jitter applied inside the span.
pub const RETRY_BACKOFF_BASE: Duration = Duration::from_millis(50);
/// Upper bound on a single busy-retry sleep.
pub const RETRY_BACKOFF_CAP: Duration = Duration::from_millis(250);
/// Prefix of the pool-busy acquire error. Only errors carrying this prefix are
/// retried; connector/setup and query errors are never retried here.
pub const BUSY_TIMEOUT_PREFIX: &str = "busy: database pool acquire timed out";
/// Prefix of the bounded cold-connect settle error. It is deliberately not
/// busy-prefixed, so it is never retried as pool saturation.
pub const CONNECT_SETTLE_PREFIX: &str = "connect: database pool connector did not settle";
/// Stable reason code logged (and carried in the
/// `X-Spawn-Unavailable-Reason` response header) for a saturation timeout after
/// the bounded busy retries were exhausted.
pub const REASON_POOL_BUSY: &str = "pool_busy";
/// Stable reason code for the bounded cold-connect settle cap.
pub const REASON_CONNECT_SETTLE: &str = "connect_settle";
/// Stable reason code for a connector that failed to establish a slot
/// (refused, connect timeout, startup failure, ...).
pub const REASON_CONNECTOR_ERROR: &str = "connector_error";
/// Upper bound on how long an acquire waits for in-flight cold-pool connectors
/// to settle. The production connector bounds its own attempt with a 5 s
/// `connect_timeout`; this pool-level cap additionally covers a connector that
/// ignores that bound, so a restart stampede waits instead of returning `busy`
/// while slots are merely connecting, yet can never hang a worker forever.
pub const DEFAULT_CONNECT_WAIT: Duration = Duration::from_secs(15);

struct PoolInner<S> {
    idle: VecDeque<S>,
    /// Total occupied slots: idle connections, connectors currently in flight,
    /// and stores checked out by callers.
    live: usize,
    /// Slots whose connector call is currently running. In-flight connectors
    /// are not saturated checkouts: waiters block on these instead of busy.
    connecting: usize,
}

/// Snapshot of pool occupancy and busy-timeout counters for status surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    /// Configured maximum live connections.
    pub capacity: usize,
    /// Connections currently checked out or being established.
    pub live: usize,
    /// Live connections idle and ready to hand out.
    pub idle: usize,
    /// Slots whose connector call is currently in flight.
    pub connecting: usize,
    /// Acquire attempts that ended in a busy timeout (including retried ones).
    pub acquire_timeouts: u64,
    /// Number of busy retries actually scheduled after a timeout.
    pub busy_retries: u64,
    /// Number of connector-failure retries actually scheduled.
    pub connector_retries: u64,
}

pub(crate) struct PgPool<S = PostgresStore> {
    connector: Arc<dyn Fn() -> Result<S, String> + Send + Sync>,
    capacity: usize,
    acquire_timeout: Duration,
    connect_wait: Duration,
    inner: Mutex<PoolInner<S>>,
    available: Condvar,
    acquire_timeouts: AtomicU64,
    busy_retries: AtomicU64,
    connector_retries: AtomicU64,
}

impl<S: Send + 'static> PgPool<S> {
    /// Creates a pool with an explicit per-attempt acquire timeout.
    ///
    /// Production wires [`DEFAULT_DB_ACQUIRE_MS`] (or the
    /// `SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS` override) from [`crate::config::Config`].
    pub(crate) fn with_acquire_timeout(
        connector: Arc<dyn Fn() -> Result<S, String> + Send + Sync>,
        capacity: usize,
        acquire_timeout: Duration,
    ) -> Self {
        Self {
            connector,
            capacity: capacity.max(1),
            acquire_timeout,
            connect_wait: DEFAULT_CONNECT_WAIT,
            inner: Mutex::new(PoolInner {
                idle: VecDeque::new(),
                live: 0,
                connecting: 0,
            }),
            available: Condvar::new(),
            acquire_timeouts: AtomicU64::new(0),
            busy_retries: AtomicU64::new(0),
            connector_retries: AtomicU64::new(0),
        }
    }

    /// Overrides the cold-connect settle cap in tests (production keeps
    /// [`DEFAULT_CONNECT_WAIT`]).
    #[cfg(test)]
    pub(crate) fn with_connect_wait(mut self, wait: Duration) -> Self {
        self.connect_wait = wait.max(Duration::from_millis(1));
        self
    }

    /// Current occupancy and timeout counters.
    pub(crate) fn stats(&self) -> PoolStats {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        PoolStats {
            capacity: self.capacity,
            live: inner.live,
            idle: inner.idle.len(),
            connecting: inner.connecting,
            acquire_timeouts: self.acquire_timeouts.load(Ordering::Relaxed),
            busy_retries: self.busy_retries.load(Ordering::Relaxed),
            connector_retries: self.connector_retries.load(Ordering::Relaxed),
        }
    }

    /// Acquires a connection, waiting up to the configured timeout.
    pub(crate) fn acquire(&self) -> Result<PooledStore<'_, S>, String> {
        self.acquire_wait(self.acquire_timeout)
    }

    /// Acquires a connection, waiting at most `timeout`.
    ///
    /// `timeout` bounds the wait for a connection under genuine saturation
    /// (every slot checked out by a caller); that expiry returns the retryable
    /// busy error. While the pool is cold and capacity slots are still being
    /// established by connectors, waiters instead wait for those connectors to
    /// settle, bounded by [`DEFAULT_CONNECT_WAIT`], and never classify the
    /// in-flight connectors as saturated checkouts.
    pub(crate) fn acquire_wait(&self, timeout: Duration) -> Result<PooledStore<'_, S>, String> {
        let started = Instant::now();
        let connect_deadline = started + self.connect_wait;
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        // The saturation budget starts only once no connector is in flight, so
        // time spent waiting for a slow cold connect does not eat into the wait
        // for the connections those connectors produce.
        let mut saturation_deadline: Option<Instant> = None;
        loop {
            if let Some(store) = inner.idle.pop_front() {
                return Ok(PooledStore {
                    pool: self,
                    store: Some(store),
                    discard: false,
                });
            }
            if inner.live < self.capacity {
                inner.live += 1;
                inner.connecting += 1;
                drop(inner);
                match (self.connector)() {
                    Ok(store) => {
                        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                        inner.connecting = inner.connecting.saturating_sub(1);
                        // Wake waiters so they re-evaluate the checkout state
                        // (the new store itself stays owned by this caller until
                        // it is dropped back to `idle`).
                        self.available.notify_all();
                        return Ok(PooledStore {
                            pool: self,
                            store: Some(store),
                            discard: false,
                        });
                    }
                    Err(error) => {
                        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                        inner.live = inner.live.saturating_sub(1);
                        inner.connecting = inner.connecting.saturating_sub(1);
                        self.available.notify_all();
                        // Connector failures are not pool-busy: never retried by
                        // `acquire_with_busy_retry`.
                        return Err(error);
                    }
                }
            }
            // The pool is full and `idle` is empty. `connecting` is the number of
            // slots whose connector is still in flight; the rest are checked out.
            let connecting = inner.connecting;
            if connecting > 0 {
                let remaining = connect_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(self.connect_settle_timeout_error(&inner, started.elapsed()));
                }
                let (guard, _wait_res) = self
                    .available
                    .wait_timeout(inner, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                inner = guard;
                continue;
            }
            let deadline = *saturation_deadline.get_or_insert_with(|| Instant::now() + timeout);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.busy_timeout_error(&inner, started.elapsed()));
            }
            let (guard, wait_res) = self
                .available
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if wait_res.timed_out()
                && inner.idle.is_empty()
                && inner.connecting == 0
                && inner.live >= self.capacity
            {
                return Err(self.busy_timeout_error(&inner, started.elapsed()));
            }
        }
    }

    /// Acquires a connection with bounded retries for both pool saturation and
    /// connector establishment failures.
    ///
    /// `busy_retries` and `connector_retries` count *additional* attempts after
    /// the first failure for each class. The two classes are classified via
    /// [`acquire_failure_reason`] and kept distinct in the structured retry
    /// log lines and the final reason code. `connect_settle` errors are not
    /// retried: waiting for other in-flight connectors is already bounded by
    /// [`DEFAULT_CONNECT_WAIT`], and re-entering the pool cannot speed up a
    /// connector that is still running.
    ///
    /// `budget` bounds the retry phase of this acquire: the saturation wait of
    /// each attempt is capped to the remaining budget, and no backoff sleep
    /// is scheduled once the deadline has passed. A connector call itself
    /// keeps the production connector's own 5 s `connect_timeout`, so one
    /// in-flight attempt may overrun the budget by that cap. The total number
    /// of attempts is additionally bounded by the two retry counts.
    pub(crate) fn acquire_with_recovery(
        &self,
        busy_retries: u32,
        connector_retries: u32,
        base_backoff: Duration,
        budget: Duration,
    ) -> Result<PooledStore<'_, S>, String> {
        let deadline = Instant::now() + budget.max(Duration::from_millis(1));
        let mut busy_done = 0u32;
        let mut connector_done = 0u32;
        loop {
            // Never hand a zero/negative saturation wait to the state machine;
            // the deadline check below prevents further attempts after expiry.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = self
                .acquire_timeout
                .min(remaining.max(Duration::from_millis(1)));
            match self.acquire_wait(wait) {
                Ok(store) => return Ok(store),
                Err(error) => {
                    let reason = acquire_failure_reason(&error);
                    let retry_index = match reason {
                        REASON_POOL_BUSY if busy_done < busy_retries => {
                            let index = busy_done;
                            busy_done += 1;
                            self.busy_retries.fetch_add(1, Ordering::Relaxed);
                            Some(index)
                        }
                        REASON_CONNECTOR_ERROR if connector_done < connector_retries => {
                            let index = connector_done;
                            connector_done += 1;
                            self.connector_retries.fetch_add(1, Ordering::Relaxed);
                            Some(index)
                        }
                        _ => None,
                    };
                    let Some(retry_index) = retry_index else {
                        return Err(error);
                    };
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(error);
                    }
                    let backoff = jittered_backoff(base_backoff, retry_index).min(remaining);
                    if reason == REASON_CONNECTOR_ERROR {
                        let stats = self.stats();
                        eprintln!(
                            "spawn-node-gateway: db pool connector failed reason={REASON_CONNECTOR_ERROR} next_attempt={}/{} (pool live={}/{} idle={} connecting={}): {error}; retrying",
                            connector_done + 1,
                            connector_retries + 1,
                            stats.live,
                            stats.capacity,
                            stats.idle,
                            stats.connecting,
                        );
                    }
                    if !backoff.is_zero() {
                        std::thread::sleep(backoff);
                    }
                }
            }
        }
    }

    /// #1801 busy-only policy retained for the original retry tests: no
    /// connector retries and a generous total budget so the historical
    /// `(retries + 1) * acquire_timeout` sequence is preserved exactly.
    #[cfg(test)]
    pub(crate) fn acquire_with_busy_retry(
        &self,
        max_retries: u32,
        base_backoff: Duration,
    ) -> Result<PooledStore<'_, S>, String> {
        self.acquire_with_recovery(max_retries, 0, base_backoff, Duration::from_mins(1))
    }

    /// Pre-connects idle connections before the gateway accepts traffic.
    ///
    /// Up to the configured capacity (minus connections already occupied)
    /// connector attempts run concurrently, so a cold start waits for roughly
    /// one connector timeout rather than the sum of all of them. The total
    /// wait is bounded by `timeout`: attempts still in flight when it elapses
    /// are detached, but a background settler keeps draining their results —
    /// a late successful connection is parked idle (unless the pool is already
    /// full) and a late error is ignored, so no connection is leaked and no
    /// slot counter is incremented twice.
    ///
    /// Returns the number of connections newly parked idle before the deadline.
    /// If **no** connection opens within `timeout` (the database is unreachable or
    /// too slow), returns an error so the entrypoint can fail closed and let
    /// systemd restart the process instead of serving a cold, stampeding pool.
    pub(crate) fn warm_up(self: &Arc<Self>, timeout: Duration) -> Result<usize, String> {
        let target = {
            let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            self.capacity.saturating_sub(inner.live)
        };
        if target == 0 {
            return Ok(0);
        }
        let (tx, rx) = mpsc::channel::<Result<S, String>>();
        for _ in 0..target {
            let connector = Arc::clone(&self.connector);
            let tx = tx.clone();
            // Detached on purpose: `recv_timeout` bounds the wait, and a
            // connector that outlives the deadline must not block startup.
            thread::spawn(move || {
                let _ = tx.send(connector());
            });
        }
        drop(tx);
        let started = Instant::now();
        let mut received = 0usize;
        let mut established = 0usize;
        let mut first_error: Option<String> = None;
        while received < target {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining) {
                Ok(Ok(store)) => {
                    let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                    inner.live += 1;
                    inner.idle.push_back(store);
                    established += 1;
                    self.available.notify_all();
                }
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                    break;
                }
            }
            received += 1;
        }
        // Connectors still in flight when the deadline expired keep their
        // result channel open. Drain it off-thread so a late success is not
        // silently dropped (which would waste a connection and force a
        // duplicate connect during the reconnect stampede).
        if received < target {
            Self::spawn_late_connector_settler(Arc::clone(self), rx);
        }
        if established == 0 {
            let detail = first_error.unwrap_or_else(|| {
                format!("no connection established within {}ms", timeout.as_millis())
            });
            return Err(format!("database pool warm-up failed: {detail}"));
        }
        Ok(established)
    }

    /// Drains detached warm-up connector results after the warm-up deadline.
    ///
    /// Late successes are parked idle only while the pool has room; failures
    /// were never counted and are ignored. Every parking step wakes waiters so
    /// a request arriving during serving can immediately use the connection.
    fn spawn_late_connector_settler(pool: Arc<Self>, rx: mpsc::Receiver<Result<S, String>>) {
        thread::spawn(move || {
            while let Ok(result) = rx.recv() {
                let Ok(store) = result else {
                    continue;
                };
                let mut inner = pool.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if inner.live < pool.capacity {
                    inner.live += 1;
                    inner.idle.push_back(store);
                    pool.available.notify_all();
                }
                // Otherwise the pool is already full: dropping the late store
                // closes that extra connection without touching counters.
            }
        });
    }

    /// Builds the canonical busy error, records the timeout counter, and emits
    /// a pool-specific log line that distinguishes saturation from query
    /// failure. The returned string keeps the historical exact prefix so callers
    /// and alerts keep matching `busy`.
    fn busy_timeout_error(&self, inner: &PoolInner<S>, waited: Duration) -> String {
        self.acquire_timeouts.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "spawn-node-gateway: db pool acquire timeout after {}ms (pool live={}/{} idle={} connecting={})",
            waited.as_millis(),
            inner.live,
            self.capacity,
            inner.idle.len(),
            inner.connecting
        );
        BUSY_TIMEOUT_PREFIX.to_string()
    }

    /// Error for the bounded cold-connect wait cap. It deliberately does not
    /// carry the busy prefix: a connector that never settles is a setup failure,
    /// not pool saturation, and is therefore not retried as `busy`.
    fn connect_settle_timeout_error(&self, inner: &PoolInner<S>, waited: Duration) -> String {
        eprintln!(
            "spawn-node-gateway: db pool connector did not settle after {}ms (pool live={}/{} idle={} connecting={})",
            waited.as_millis(),
            inner.live,
            self.capacity,
            inner.idle.len(),
            inner.connecting
        );
        format!("{CONNECT_SETTLE_PREFIX} within {}ms", waited.as_millis())
    }
}

/// Returns the stable reason code for an acquire error, so callers can log and
/// label the 503 without matching free-text messages.
pub(crate) fn acquire_failure_reason(error: &str) -> &'static str {
    if is_busy_timeout(error) {
        REASON_POOL_BUSY
    } else if error.starts_with(CONNECT_SETTLE_PREFIX) {
        REASON_CONNECT_SETTLE
    } else {
        REASON_CONNECTOR_ERROR
    }
}

/// Returns true for the pool-saturation error; only these are retryable.
pub(crate) fn is_busy_timeout(error: &str) -> bool {
    error.starts_with(BUSY_TIMEOUT_PREFIX)
}

/// Atomic salt spreading jitter across concurrent retryers.
static BACKOFF_SALT: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

/// Exponential backoff with deterministic-per-call jitter in `[0, span]`.
/// The atomic salt spreads sleeps across concurrent retryers without pulling in
/// a randomness dependency.
pub(crate) fn jittered_backoff(base: Duration, retry: u32) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let shift = retry.min(3);
    let span = base.saturating_mul(1u32 << shift).min(RETRY_BACKOFF_CAP);
    let span_ns = u64::try_from(span.as_nanos()).unwrap_or(u64::MAX);
    if span_ns == 0 {
        return Duration::ZERO;
    }
    let salt = BACKOFF_SALT.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mixed = splitmix64(salt ^ u64::from(retry).wrapping_mul(0xbf58_476d_1ce4_e5b9));
    Duration::from_nanos(mixed % span_ns)
}

/// Tiny deterministic mixer used only for backoff jitter.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

pub(crate) struct PooledStore<'a, S = PostgresStore> {
    pool: &'a PgPool<S>,
    store: Option<S>,
    discard: bool,
}

impl<S> std::fmt::Debug for PooledStore<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledStore")
            .field("has_store", &self.store.is_some())
            .field("discard", &self.discard)
            .finish_non_exhaustive()
    }
}

impl<S> PooledStore<'_, S> {
    pub(crate) fn get(&self) -> &S {
        self.store.as_ref().expect("checked-out pool store present")
    }

    pub(crate) fn discard(&mut self) {
        self.discard = true;
    }
}

impl<S: Send + 'static> PooledStore<'_, S> {
    /// Occupancy snapshot of the pool this checkout belongs to.
    pub(crate) fn stats(&self) -> PoolStats {
        self.pool.stats()
    }
}

impl<S> Drop for PooledStore<'_, S> {
    fn drop(&mut self) {
        let Some(store) = self.store.take() else {
            return;
        };
        let mut inner = self
            .pool
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.discard {
            inner.live = inner.live.saturating_sub(1);
        } else {
            inner.idle.push_back(store);
        }
        self.pool.available.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    /// Fake connection stand-in: the pool only needs to store and return it.
    #[derive(Debug, PartialEq, Eq)]
    struct FakeStore {
        id: u64,
    }

    fn fake_connector(
        calls: Arc<AtomicUsize>,
    ) -> Arc<dyn Fn() -> Result<FakeStore, String> + Send + Sync> {
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(FakeStore { id: 7 })
        })
    }

    fn test_pool(capacity: usize, timeout: Duration, calls: Arc<AtomicUsize>) -> PgPool<FakeStore> {
        PgPool::with_acquire_timeout(fake_connector(calls), capacity, timeout)
    }

    /// Gateway-shaped policy: bounded connector retries under a total budget.
    fn gateway_recovery(
        pool: &PgPool<FakeStore>,
        budget: Duration,
    ) -> Result<PooledStore<'_, FakeStore>, String> {
        pool.acquire_with_recovery(
            DEFAULT_ACQUIRE_RETRIES,
            DEFAULT_CONNECTOR_RETRIES,
            Duration::from_millis(1),
            budget,
        )
    }

    /// Connector that blocks for `delay` before succeeding, modelling a slow
    /// PostgreSQL handshake while the database is finishing a dump/migration.
    fn slow_connector(
        calls: Arc<AtomicUsize>,
        delay: Duration,
    ) -> Arc<dyn Fn() -> Result<FakeStore, String> + Send + Sync> {
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            thread::sleep(delay);
            Ok(FakeStore { id: 7 })
        })
    }

    #[test]
    fn saturated_pool_returns_busy_after_timeout() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(1, Duration::from_millis(30), calls);
        let held = pool.acquire().unwrap();
        assert_eq!(held.get(), &FakeStore { id: 7 });

        let started = Instant::now();
        let err = pool.acquire_wait(Duration::from_millis(30)).unwrap_err();
        assert!(is_busy_timeout(&err), "expected busy error, got {err:?}");
        assert_eq!(err, BUSY_TIMEOUT_PREFIX);
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert_eq!(pool.stats().acquire_timeouts, 1);

        // Releasing the sole connection wakes waiters immediately.
        drop(held);
        let next = pool.acquire().unwrap();
        assert_eq!(next.get(), &FakeStore { id: 7 });
    }

    #[test]
    fn frees_connection_within_retry_budget_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(test_pool(1, Duration::from_millis(40), calls));
        let ready = Arc::new(Barrier::new(2));

        let holder_pool = Arc::clone(&pool);
        let holder_ready = Arc::clone(&ready);
        let holder = thread::spawn(move || {
            let conn = holder_pool.acquire().unwrap();
            holder_ready.wait();
            thread::sleep(Duration::from_millis(60));
            drop(conn);
        });
        // The holder has checked out the only connection before we start.
        ready.wait();

        let started = Instant::now();
        let result = pool.acquire_with_busy_retry(2, Duration::from_millis(2));
        assert!(
            result.is_ok(),
            "expected retry to catch the released connection"
        );
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(2),
            "retry should succeed promptly after release, waited {waited:?}"
        );
        holder.join().unwrap();

        let stats = pool.stats();
        assert!(stats.acquire_timeouts >= 1, "first attempt must time out");
        assert!(stats.busy_retries >= 1, "at least one busy retry happened");
    }

    #[test]
    fn exhausted_retries_still_returns_busy_and_counts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(1, Duration::from_millis(15), calls);
        let _held = pool.acquire().unwrap();

        let err = pool
            .acquire_with_busy_retry(2, Duration::from_millis(1))
            .unwrap_err();
        assert!(is_busy_timeout(&err));
        let stats = pool.stats();
        // Three attempts total (initial + two retries), each timing out once.
        assert_eq!(stats.acquire_timeouts, 3);
        assert_eq!(stats.busy_retries, 2);
    }

    #[test]
    fn non_busy_connector_error_is_not_retried() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let connector: Arc<dyn Fn() -> Result<FakeStore, String> + Send + Sync> =
            Arc::new(move || {
                attempts_clone.fetch_add(1, Ordering::SeqCst);
                Err("connect: connection refused".to_string())
            });
        let pool = PgPool::with_acquire_timeout(connector, 2, Duration::from_millis(20));

        let err = pool
            .acquire_with_busy_retry(2, Duration::from_millis(1))
            .unwrap_err();
        assert_eq!(err, "connect: connection refused");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(pool.stats().busy_retries, 0);
        assert_eq!(pool.stats().acquire_timeouts, 0);
    }

    /// Connector that fails the first `failures` calls with a non-busy
    /// establishment error, then succeeds. Models a database that is briefly
    /// unreachable during the dump/restart window.
    fn flaky_connector(
        failures: usize,
        calls: Arc<AtomicUsize>,
    ) -> Arc<dyn Fn() -> Result<FakeStore, String> + Send + Sync> {
        Arc::new(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n <= failures {
                Err(format!("connect: connection refused (attempt {n})"))
            } else {
                Ok(FakeStore { id: n as u64 })
            }
        })
    }

    #[test]
    fn connector_failure_then_success_within_budget_returns_connection() {
        // Regression for the +5 s `connector_error` 503: a failed establishment
        // followed by recovery inside the budget must be retried, not answered.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = PgPool::with_acquire_timeout(
            flaky_connector(1, Arc::clone(&calls)),
            2,
            Duration::from_millis(50),
        );

        let store = gateway_recovery(&pool, Duration::from_secs(2))
            .expect("connector failure followed by success must retry");
        assert_eq!(store.get(), &FakeStore { id: 2 });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let stats = pool.stats();
        assert_eq!(stats.connector_retries, 1);
        assert_eq!(stats.busy_retries, 0);
        assert_eq!(stats.acquire_timeouts, 0);
    }

    #[test]
    fn connector_failures_exhausting_retries_stay_non_busy() {
        // Beyond the retry count the request is unavailable, but the reason
        // class must remain connector_error (never pool_busy) so logs/alerts
        // distinguish establishment failure from saturation.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = PgPool::with_acquire_timeout(
            flaky_connector(usize::MAX, Arc::clone(&calls)),
            2,
            Duration::from_millis(50),
        );

        let err = gateway_recovery(&pool, Duration::from_secs(2)).unwrap_err();
        assert!(
            err.starts_with("connect: connection refused"),
            "unexpected error: {err:?}"
        );
        assert!(!is_busy_timeout(&err));
        assert_eq!(acquire_failure_reason(&err), REASON_CONNECTOR_ERROR);
        // Initial attempt plus DEFAULT_CONNECTOR_RETRIES additional attempts.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let stats = pool.stats();
        assert_eq!(stats.connector_retries, 2);
        assert_eq!(stats.busy_retries, 0);
        assert_eq!(stats.acquire_timeouts, 0);
    }

    #[test]
    fn connector_failures_beyond_budget_return_non_busy_promptly() {
        // A tight total budget stops the retry phase even with a large retry
        // count; the connector class is preserved and the call is bounded.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = PgPool::with_acquire_timeout(
            flaky_connector(usize::MAX, Arc::clone(&calls)),
            2,
            Duration::from_millis(50),
        );

        let started = Instant::now();
        let err = pool
            .acquire_with_recovery(0, 100, Duration::from_millis(1), Duration::from_millis(40))
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "budget must bound connector retries, waited {:?}",
            started.elapsed()
        );
        assert!(!is_busy_timeout(&err));
        assert_eq!(acquire_failure_reason(&err), REASON_CONNECTOR_ERROR);
        let attempts = calls.load(Ordering::SeqCst);
        assert!((2..=101).contains(&attempts), "attempts={attempts}");
    }

    #[test]
    fn saturated_pool_with_gateway_policy_still_returns_busy_after_retries() {
        // Requirement (d): genuine saturation keeps the #1801 bounded busy
        // retry sequence and the canonical busy error; connector attempts are
        // not made while every slot is checked out.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(test_pool(1, Duration::from_millis(20), Arc::clone(&calls)));
        let held = pool.acquire().unwrap();

        let err = gateway_recovery(&pool, Duration::from_secs(5)).unwrap_err();
        assert!(is_busy_timeout(&err), "expected busy error, got {err:?}");
        assert_eq!(err, BUSY_TIMEOUT_PREFIX);
        let stats = pool.stats();
        assert_eq!(stats.acquire_timeouts, 3);
        assert_eq!(stats.busy_retries, 2);
        assert_eq!(stats.connector_retries, 0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no connector under saturation"
        );

        drop(held);
    }

    #[test]
    fn settle_error_is_not_retried_by_gateway_policy() {
        // The cold-connect settle cap stays a non-retryable setup class even
        // when connector retries are enabled for ordinary establishment errors.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(
            PgPool::with_acquire_timeout(
                slow_connector(Arc::clone(&calls), Duration::from_millis(300)),
                1,
                Duration::from_millis(50),
            )
            .with_connect_wait(Duration::from_millis(80)),
        );
        let holder = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.acquire().map(|_| ()))
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        let error = gateway_recovery(&pool, Duration::from_secs(2)).unwrap_err();
        assert!(
            error.starts_with(CONNECT_SETTLE_PREFIX),
            "expected settle error, got {error:?}"
        );
        assert_eq!(acquire_failure_reason(&error), REASON_CONNECT_SETTLE);
        assert!(!is_busy_timeout(&error));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(pool.stats().connector_retries, 0);
        holder.join().unwrap().unwrap();
    }

    #[test]
    fn discard_frees_slot_without_returning_store() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(1, Duration::from_millis(20), Arc::clone(&calls));
        {
            let mut conn = pool.acquire().unwrap();
            conn.discard();
        }
        let stats = pool.stats();
        assert_eq!(stats.live, 0);
        assert_eq!(stats.idle, 0);
        // A discarded connection is replaced by a fresh connector call.
        let _again = pool.acquire().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cold_pool_waiters_wait_for_connecting_slots_instead_of_busy() {
        // Regression for the restart stampede: the first `capacity` callers are
        // blocked inside a slow connector; overflow callers must wait for those
        // slots rather than count in-flight connectors as saturated checkouts.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PgPool::with_acquire_timeout(
            slow_connector(Arc::clone(&calls), Duration::from_millis(200)),
            2,
            // Deliberately shorter than the connector latency: the old state
            // machine would time out here and emit `busy`.
            Duration::from_millis(40),
        ));
        let callers = 8;
        let barrier = Arc::new(Barrier::new(callers));
        let mut handles = Vec::with_capacity(callers);
        for _ in 0..callers {
            let pool = Arc::clone(&pool);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let store = pool.acquire_with_busy_retry(2, Duration::from_millis(1))?;
                drop(store);
                Ok::<(), String>(())
            }));
        }

        let mut busy = 0usize;
        for handle in handles {
            match handle.join().expect("caller thread") {
                Ok(()) => {}
                Err(error) => {
                    if is_busy_timeout(&error) {
                        busy += 1;
                    } else {
                        panic!("unexpected non-busy acquire error: {error:?}");
                    }
                }
            }
        }
        assert_eq!(busy, 0, "cold connectors must not produce busy refusals");
        let stats = pool.stats();
        assert_eq!(
            stats.acquire_timeouts, 0,
            "no saturation timeout while connecting"
        );
        assert_eq!(stats.busy_retries, 0);
        // Only the capacity slots are ever connected; waiters reuse the idle
        // stores the first callers drop.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn warm_up_connects_at_most_capacity_and_parks_idle() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PgPool::with_acquire_timeout(
            fake_connector(Arc::clone(&calls)),
            3,
            Duration::from_millis(50),
        ));

        let started = Instant::now();
        let warmed = pool.warm_up(Duration::from_secs(2)).unwrap();
        assert_eq!(warmed, 3);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "one attempt per capacity slot"
        );
        let stats = pool.stats();
        assert_eq!(stats.capacity, 3);
        assert_eq!(stats.idle, 3);
        assert_eq!(stats.live, 3);

        // A second warm-up must not open connections beyond capacity.
        let again = pool.warm_up(Duration::from_secs(1)).unwrap();
        assert_eq!(again, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn warm_up_is_bounded_when_connector_hangs() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PgPool::with_acquire_timeout(
            slow_connector(Arc::clone(&calls), Duration::from_secs(5)),
            2,
            Duration::from_millis(50),
        ));

        let started = Instant::now();
        let error = pool.warm_up(Duration::from_millis(80)).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "warm-up must return within its timeout, waited {:?}",
            started.elapsed()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "at most capacity attempts");
        assert!(
            error.contains("warm-up"),
            "expected a warm-up failure, got {error:?}"
        );
        // A failed warm-up parks no connections and leaves the pool usable.
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(pool.stats().live, 0);
    }

    #[test]
    fn checked_out_saturation_still_returns_busy_after_budget() {
        // Contrast with the cold-connect case: once every slot is checked out,
        // the bounded retry budget still exhausts to the canonical busy error.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(test_pool(2, Duration::from_millis(20), Arc::clone(&calls)));
        let first = pool.acquire().unwrap();
        let second = pool.acquire().unwrap();

        let error = pool
            .acquire_with_busy_retry(2, Duration::from_millis(1))
            .unwrap_err();
        assert!(is_busy_timeout(&error));
        let stats = pool.stats();
        assert_eq!(
            stats.acquire_timeouts, 3,
            "initial attempt plus two retries"
        );
        assert_eq!(stats.busy_retries, 2);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "no extra connector under saturation"
        );

        drop(first);
        drop(second);
    }

    #[test]
    fn warm_up_salvages_late_connectors_after_partial_deadline() {
        // Regression for the restart stampede: a connector still in flight when
        // the warm-up deadline elapses used to have its late store dropped and
        // its slot silently missing, forcing duplicate connects as soon as
        // serving began. The detached settler must park the late connection
        // idle, keep the live/idle counters consistent, and reuse it without
        // opening extra slots.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_conn = Arc::clone(&calls);
        let connector: Arc<dyn Fn() -> Result<FakeStore, String> + Send + Sync> =
            Arc::new(move || {
                let n = calls_conn.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(FakeStore { id: 1 });
                }
                thread::sleep(Duration::from_millis(150));
                Ok(FakeStore { id: 7 })
            });
        let pool = Arc::new(PgPool::with_acquire_timeout(
            connector,
            3,
            Duration::from_millis(50),
        ));

        let warmed = Arc::clone(&pool)
            .warm_up(Duration::from_millis(40))
            .expect("one early connection is enough for partial warm-up");
        assert_eq!(warmed, 1);
        // Before the late connectors settle, only the parked store is counted;
        // warm-up never reserved the detached slots, so there is no leak.
        let stats = pool.stats();
        assert_eq!((stats.live, stats.idle, stats.connecting), (1, 1, 0));

        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.stats().idle < 3 {
            assert!(
                Instant::now() < deadline,
                "late connectors must be parked by the settler"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3, "no duplicate attempts");
        let stats = pool.stats();
        assert_eq!((stats.live, stats.idle), (3, 3));

        // Serving reuses the salvaged stores: no new connector beyond capacity.
        let first = pool.acquire().unwrap();
        let second = pool.acquire().unwrap();
        let third = pool.acquire().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        drop((first, second, third));
        let stats = pool.stats();
        assert_eq!((stats.live, stats.idle), (3, 3));
    }

    #[test]
    fn warm_up_late_connector_is_dropped_when_pool_is_full() {
        // If serving already filled every tracked slot while a warm-up
        // connector was still in flight, its late store is an extra physical
        // connection: close it without exceeding capacity or corrupting counters.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_conn = Arc::clone(&calls);
        let connector: Arc<dyn Fn() -> Result<FakeStore, String> + Send + Sync> =
            Arc::new(move || {
                let n = calls_conn.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    Ok(FakeStore { id: 1 })
                } else {
                    thread::sleep(Duration::from_millis(120));
                    Ok(FakeStore { id: 7 })
                }
            });
        let pool = Arc::new(PgPool::with_acquire_timeout(
            connector,
            2,
            Duration::from_millis(50),
        ));
        Arc::clone(&pool)
            .warm_up(Duration::from_millis(30))
            .unwrap();
        // Check out the parked store and fill the second slot lazily. The
        // second acquire blocks on a connector, giving the detached warm-up
        // connector time to settle while the pool is full.
        let first = pool.acquire().unwrap();
        let second = pool.acquire().unwrap();
        thread::sleep(Duration::from_millis(50));
        let stats = pool.stats();
        assert_eq!(stats.live, 2, "capacity never exceeded");
        assert_eq!(stats.idle, 0);
        drop((first, second));
        let stats = pool.stats();
        assert_eq!((stats.live, stats.idle), (2, 2));
    }

    #[test]
    fn connect_settle_timeout_is_non_busy_and_not_retried() {
        // The bounded cold-connect cap error must stay non-busy: the busy retry
        // policy must not turn a setup/settle failure into extra 15 s waits.
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(
            PgPool::with_acquire_timeout(
                slow_connector(Arc::clone(&calls), Duration::from_millis(300)),
                1,
                Duration::from_millis(50),
            )
            .with_connect_wait(Duration::from_millis(80)),
        );
        let holder = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || {
                pool.acquire_with_busy_retry(2, Duration::from_millis(1))
                    .map(|_| ())
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        let error = pool
            .acquire_with_busy_retry(2, Duration::from_millis(1))
            .unwrap_err();
        assert!(
            error.starts_with(CONNECT_SETTLE_PREFIX),
            "expected settle error, got {error:?}"
        );
        assert!(!is_busy_timeout(&error));
        assert_eq!(acquire_failure_reason(&error), REASON_CONNECT_SETTLE);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "settle errors are not retried"
        );
        assert_eq!(pool.stats().busy_retries, 0);
        assert_eq!(pool.stats().acquire_timeouts, 0);
        holder.join().unwrap().unwrap();
    }

    #[test]
    fn acquire_failure_reason_distinguishes_classes() {
        assert_eq!(
            acquire_failure_reason(BUSY_TIMEOUT_PREFIX),
            REASON_POOL_BUSY
        );
        assert_eq!(
            acquire_failure_reason(&format!("{CONNECT_SETTLE_PREFIX} within 15000ms")),
            REASON_CONNECT_SETTLE
        );
        assert_eq!(
            acquire_failure_reason("connect: connection refused"),
            REASON_CONNECTOR_ERROR
        );
    }
}
