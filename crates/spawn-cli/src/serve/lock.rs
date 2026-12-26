//! Poison-tolerant mutex helper shared across `serve` submodules without coupling to `serve.rs`.

use std::sync::{Mutex, MutexGuard, PoisonError};

pub(in crate::serve) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
