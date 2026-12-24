//! Bounded synchronous PostgreSQL connection pool shared across gateway workers.
//!
//! The pool is generic over the stored connection type (`S`, default
//! [`PostgresStore`]) so the acquire/retry state machine can be unit-tested with
//! a fake connector without a live PostgreSQL server.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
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
/// Base delay for the first busy-retry backoff; each subsequent retry doubles
/// the span up to [`RETRY_BACKOFF_CAP`], with jitter applied inside the span.
pub const RETRY_BACKOFF_BASE: Duration = Duration::from_millis(50);
/// Upper bound on a single busy-retry sleep.
pub const RETRY_BACKOFF_CAP: Duration = Duration::from_millis(250);
/// Prefix of the pool-busy acquire error. Only errors carrying this prefix are
/// retried; connector/setup and query errors are never retried here.
pub const BUSY_TIMEOUT_PREFIX: &str = "busy: database pool acquire timed out";

struct PoolInner<S> {
    idle: VecDeque<S>,
    live: usize,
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
    /// Acquire attempts that ended in a busy timeout (including retried ones).
    pub acquire_timeouts: u64,
    /// Number of busy retries actually scheduled after a timeout.
    pub busy_retries: u64,
}

pub(crate) struct PgPool<S = PostgresStore> {
    connector: Arc<dyn Fn() -> Result<S, String> + Send + Sync>,
    capacity: usize,
    acquire_timeout: Duration,
    inner: Mutex<PoolInner<S>>,
    available: Condvar,
    acquire_timeouts: AtomicU64,
    busy_retries: AtomicU64,
}

impl<S: Send> PgPool<S> {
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
            inner: Mutex::new(PoolInner {
                idle: VecDeque::new(),
                live: 0,
            }),
            available: Condvar::new(),
            acquire_timeouts: AtomicU64::new(0),
            busy_retries: AtomicU64::new(0),
        }
    }

    /// Current occupancy and timeout counters.
    pub(crate) fn stats(&self) -> PoolStats {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        PoolStats {
            capacity: self.capacity,
            live: inner.live,
            idle: inner.idle.len(),
            acquire_timeouts: self.acquire_timeouts.load(Ordering::Relaxed),
            busy_retries: self.busy_retries.load(Ordering::Relaxed),
        }
    }

    /// Acquires a connection, waiting up to the configured timeout.
    pub(crate) fn acquire(&self) -> Result<PooledStore<'_, S>, String> {
        self.acquire_wait(self.acquire_timeout)
    }

    /// Acquires a connection, waiting at most `timeout`.
    pub(crate) fn acquire_wait(&self, timeout: Duration) -> Result<PooledStore<'_, S>, String> {
        let started = Instant::now();
        let deadline = started + timeout;
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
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
                drop(inner);
                match (self.connector)() {
                    Ok(store) => {
                        return Ok(PooledStore {
                            pool: self,
                            store: Some(store),
                            discard: false,
                        });
                    }
                    Err(error) => {
                        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                        inner.live = inner.live.saturating_sub(1);
                        self.available.notify_all();
                        // Connector failures are not pool-busy: never retried by
                        // `acquire_with_busy_retry`.
                        return Err(error);
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.busy_timeout_error(&inner, started.elapsed()));
            }
            let (guard, wait_res) = self
                .available
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if wait_res.timed_out() && inner.idle.is_empty() && inner.live >= self.capacity {
                return Err(self.busy_timeout_error(&inner, started.elapsed()));
            }
        }
    }

    /// Acquires a connection, retrying only busy pool-timeout errors.
    ///
    /// `max_retries` is the number of *additional* attempts after the first
    /// failure (so `2` means at most three acquire attempts). Backoff is
    /// exponential with jitter and capped at [`RETRY_BACKOFF_CAP`]; the total
    /// wait is therefore bounded by `(max_retries + 1) * acquire_timeout` plus
    /// the capped backoffs. Any non-busy connector error is returned
    /// immediately and is never retried.
    pub(crate) fn acquire_with_busy_retry(
        &self,
        max_retries: u32,
        base_backoff: Duration,
    ) -> Result<PooledStore<'_, S>, String> {
        let mut retry = 0u32;
        loop {
            match self.acquire() {
                Ok(store) => return Ok(store),
                Err(error) if is_busy_timeout(&error) && retry < max_retries => {
                    self.busy_retries.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(jittered_backoff(base_backoff, retry));
                    retry += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Builds the canonical busy error, records the timeout counter, and emits
    /// a pool-specific log line that distinguishes saturation from query
    /// failure. The returned string keeps the historical exact prefix so callers
    /// and alerts keep matching `busy`.
    fn busy_timeout_error(&self, inner: &PoolInner<S>, waited: Duration) -> String {
        self.acquire_timeouts.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "spawn-node-gateway: db pool acquire timeout after {}ms (pool live={}/{} idle={})",
            waited.as_millis(),
            inner.live,
            self.capacity,
            inner.idle.len()
        );
        BUSY_TIMEOUT_PREFIX.to_string()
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
fn jittered_backoff(base: Duration, retry: u32) -> Duration {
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
}
