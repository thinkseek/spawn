//! Bounded synchronous PostgreSQL connection pool shared across gateway workers.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use spawn_postgres::PostgresStore;

use crate::gateway::Connector;

/// Default maximum live PostgreSQL connections (`SPAWN_NODE_GATEWAY_DB_POOL`).
pub const DEFAULT_DB_POOL: usize = 6;
/// Maximum wait for a free connection before returning a busy error.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

struct PoolInner {
    idle: VecDeque<PostgresStore>,
    live: usize,
}

pub(crate) struct PgPool {
    connector: Connector,
    capacity: usize,
    inner: Mutex<PoolInner>,
    available: Condvar,
}

impl PgPool {
    pub(crate) fn new(connector: Connector, capacity: usize) -> Self {
        Self {
            connector,
            capacity: capacity.max(1),
            inner: Mutex::new(PoolInner {
                idle: VecDeque::new(),
                live: 0,
            }),
            available: Condvar::new(),
        }
    }

    pub(crate) fn acquire(&self) -> Result<PooledStore<'_>, String> {
        self.acquire_timeout(ACQUIRE_TIMEOUT)
    }

    pub(crate) fn acquire_timeout(&self, timeout: Duration) -> Result<PooledStore<'_>, String> {
        let deadline = Instant::now() + timeout;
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
                        return Err(error);
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("busy: database pool acquire timed out".to_string());
            }
            let (guard, wait_res) = self
                .available
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if wait_res.timed_out() && inner.idle.is_empty() && inner.live >= self.capacity {
                return Err("busy: database pool acquire timed out".to_string());
            }
        }
    }
}

pub(crate) struct PooledStore<'a> {
    pool: &'a PgPool,
    store: Option<PostgresStore>,
    discard: bool,
}

impl PooledStore<'_> {
    pub(crate) fn get(&self) -> &PostgresStore {
        self.store.as_ref().expect("checked-out pool store present")
    }

    pub(crate) fn discard(&mut self) {
        self.discard = true;
    }
}

impl Drop for PooledStore<'_> {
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
