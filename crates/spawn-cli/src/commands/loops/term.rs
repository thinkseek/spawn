//! What `spawn loop` acts with while it leads ([`leader::Term`]'s
//! runtime): the merged engine — the Bridge, the Observer and their shared
//! store ([`crate::runtime::Runtime`]) — plus the term-scoped housekeeping
//! thread ([`super::housekeeping::Housekeeping`]: the cost fold, the alerts
//! monitor, the storage/core-lines samples and grading upkeep) and the
//! collectors that write beside the passes — the transcript archive's cost
//! count ([`cost::archive::start`]), the other sessions' cost count
//! ([`cost::sessions::start`]) and the engines' capability probe
//! ([`crate::serve::capabilities::start`]). All of it is built when the loop
//! takes the lead, with the new term's fence on every connection it opens:
//! the engine's store uses the process-global fence, while the term-scoped
//! housekeeping and collector threads receive the term's captured
//! [`LoopFence`] explicitly and open their stores through
//! [`crate::config::open_store_with_fence`], so a retired term's threads can
//! never inherit a newer term's global fence. Everything is dropped when the
//! loop gives the lead up: a standby starts none of it.
//!
//! Drop order is load-bearing: the housekeeping thread is stopped and
//! drained first (its storage-bytes script cancelled), then the collector
//! stop flags are set, then the engine drops (the Bridge's queued pushes
//! made, its worker lock released) — all while [`leader::Term`]'s lock
//! session still holds the fence and drops after this runtime.
//!
//! [`leader::Term`]: super::leader::Term

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use spawn_postgres::LoopFence;

use crate::Flags;
use crate::cost;
use crate::runtime::RelaySource;

use super::housekeeping::{HkReload, Housekeeping, Running};

/// A leader's runtime: the engine the passes drive, the term's
/// housekeeping thread and the process-collector threads.
pub(super) struct Runtime {
    /// Stopped and drained first on drop.
    _housekeeping: Running,
    /// Flagged to stop next (their threads are detached watchers).
    _collectors: Collectors,
    /// The Bridge/Observer/store engine the passes call.
    pub(super) engine: crate::runtime::Runtime,
}

#[cfg(test)]
impl Runtime {
    /// A runtime with no housekeeping or collector threads, for Fleet tests
    /// that drive `bridge_work`/`wait` directly over a real engine.
    pub(super) fn inert(engine: crate::runtime::Runtime) -> Self {
        Self {
            _housekeeping: Running::inert("test-term-housekeeping"),
            _collectors: Collectors::inert(),
            engine,
        }
    }
}

/// What a leader's runtime is built from, read once at the loop's start.
pub(super) struct Recipe<'a> {
    pub(super) flags: &'a Flags,
    pub(super) root: Option<&'a Path>,
    pub(super) home: Option<PathBuf>,
    pub(super) prices: &'a cost::Prices,
    /// The process-long disk-reload handle shared with the fleet.
    pub(super) hk: Arc<HkReload>,
    /// The disk thresholds seeded into this term's alerts monitor.
    pub(super) disk: (u64, u64),
    /// The housekeeping pass interval (the loop interval).
    pub(super) interval: Duration,
}

impl Recipe<'_> {
    /// The runtime of the term `fence` names, its model relay from
    /// `relay`: the engine's store carries the fence through
    /// `crate::config`'s process-global `fence_connections`, and the
    /// housekeeping and collector threads get the same captured `fence`
    /// explicitly (they must not read the mutable global after a newer term
    /// promotes).
    pub(super) fn build(&self, fence: &LoopFence, relay: &RelaySource) -> Result<Runtime, String> {
        crate::config::fence_connections(fence);
        let engine = crate::runtime::runtime(self.flags, relay)?;
        let housekeeping = Housekeeping::start_term(
            self.root,
            self.prices.clone(),
            Arc::clone(&self.hk),
            self.disk,
            self.interval,
            fence,
        )?;
        let collectors = Collectors::start(self.root, self.home.clone(), self.prices, fence);
        Ok(Runtime {
            _housekeeping: housekeeping,
            _collectors: collectors,
            engine,
        })
    }
}

/// The collectors' threads, stopped when this is dropped.
pub(super) struct Collectors {
    stop: Arc<AtomicBool>,
}

impl Collectors {
    /// Start the collectors over the workspace `root` and the account's
    /// `home`. The cost collectors open their own fenced stores with the
    /// term's captured `fence`.
    pub(super) fn start(
        root: Option<&Path>,
        home: Option<PathBuf>,
        prices: &cost::Prices,
        fence: &LoopFence,
    ) -> Self {
        let fence = fence.clone();
        Self::over(move |stop| {
            cost::archive::start(root, prices, stop, &fence);
            crate::serve::capabilities::start(stop);
            cost::sessions::start(home, root, prices, stop, &fence);
        })
    }

    /// A collector handle whose stop flag is never wired to a thread: for
    /// Fleet tests that build a term runtime without spawning collectors.
    #[cfg(test)]
    pub(super) fn inert() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The threads `start` begins, each given the stop this value sets
    /// when it is dropped.
    fn over(start: impl FnOnce(&Arc<AtomicBool>)) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        start(&stop);
        Self { stop }
    }
}

impl Drop for Collectors {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests;
