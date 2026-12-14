//! Bounded synchronous PostgreSQL connection pool shared across gateway workers.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};

use spawn_postgres::PostgresStore;

use crate::gateway::Connector;

/// Default maximum live PostgreSQL connections (`SPAWN_NODE_GATEWAY_DB_POOL`).
pub const DEFAULT_DB_POOL: usize = 6;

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
            inner = self
                .available
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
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
