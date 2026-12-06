//! Bounded shared PostgreSQL connection pool for the gateway's worker
//! threads (Track 2B: PgPool decoupling).
//!
//! Before this, every HTTP worker owned one lazily-connected
//! [`PostgresStore`] for its whole life (`SPAWN_NODE_GATEWAY_WORKERS`
//! connections, default 6). Raising the worker count to 64 for the
//! `spawn-cas-batch-v1` throughput target would have pinned 64 PostgreSQL
//! backends even though a request spends most of its time reading the
//! network and the CAS disk. The pool here is a bounded queue of idle
//! stores guarded by a `Mutex<VecDeque<_>>` plus a [`Condvar`]: a worker
//! checks a store out only for the duration of one
//! [`crate::gateway::Gateway::ledger`] call and returns it cleanly; a store
//! whose call failed is dropped instead of returned, and the pool's live
//! count is decremented so a broken connection can never leak a capacity
//! slot.
//!
//! The pool is synchronous and `std`-only, like the rest of the gateway;
//! there is no async runtime and no unsafe code.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};

use spawn_postgres::PostgresStore;

use crate::gateway::Connector;

/// Default maximum number of live PostgreSQL connections shared by all
/// worker threads (`SPAWN_NODE_GATEWAY_DB_POOL` overrides). The old
/// per-worker default was 6; the shared pool keeps that backend budget
/// while allowing 64 workers to queue for a connection.
pub const DEFAULT_DB_POOL: usize = 6;

/// The pool's guarded state: idle reusable stores and the count of stores
/// that exist (idle plus checked out).
struct PoolInner {
    idle: VecDeque<PostgresStore>,
    live: usize,
}

/// A bounded pool of [`PostgresStore`] connections shared by every gateway
/// worker. At most `capacity` live connections are ever opened; checkout
/// beyond that waits on the [`Condvar`] until a store is returned or a
/// broken slot is freed.
pub(crate) struct PgPool {
    connector: Connector,
    capacity: usize,
    inner: Mutex<PoolInner>,
    available: Condvar,
}

impl PgPool {
    /// Builds a pool opening at most `capacity` connections through
    /// `connector` (a capacity of 0 is clamped to 1).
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

    /// Checks out a connection: pops an idle store when one is queued, opens
    /// a new one while fewer than `capacity` live connections exist, or
    /// waits for a return. A connector failure frees the tentative slot and
    /// wakes a waiter; the error string is the connector's own diagnostic.
    pub(crate) fn acquire(&self) -> Result<PooledStore<'_>, String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
                        let mut inner = self
                            .inner
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        inner.live = inner.live.saturating_sub(1);
                        self.available.notify_all();
                        return Err(error);
                    }
                }
            }
            inner = self
                .available
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A connection checked out of a [`PgPool`] for one ledger call. On drop the
/// store is pushed back to the idle queue unless [`PooledStore::discard`]
/// was called, in which case the broken store is dropped and the pool's
/// live count is freed.
pub(crate) struct PooledStore<'a> {
    pool: &'a PgPool,
    store: Option<PostgresStore>,
    discard: bool,
}

impl PooledStore<'_> {
    /// The borrowed connection for the duration of one ledger call.
    pub(crate) fn get(&self) -> &PostgresStore {
        self.store
            .as_ref()
            .expect("a checked-out pool store is present")
    }

    /// Marks the connection as broken: its call failed, so it must not be
    /// returned to the idle queue.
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
            // The broken `PostgresStore` drops here, closing its backend;
            // the live slot is freed for the next acquire.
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A connector that always fails: acquire reports the error and never
    /// grows the live count beyond the failed tentative slot.
    #[test]
    fn a_failing_connector_never_leaks_a_slot() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let connector: Connector = Arc::new(move || {
            calls2.fetch_add(1, Ordering::SeqCst);
            Err("no ledger".to_string())
        });
        let pool = PgPool::new(connector, 2);
        for _ in 0..10 {
            assert!(pool.acquire().is_err());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 10);
        let inner = pool.inner.lock().unwrap();
        assert_eq!(inner.live, 0);
        assert!(inner.idle.is_empty());
    }

    /// The capacity clamps to at least one.
    #[test]
    fn capacity_is_at_least_one() {
        let connector: Connector = Arc::new(|| Err("x".to_string()));
        let pool = PgPool::new(connector, 0);
        assert_eq!(pool.capacity, 1);
    }
}
