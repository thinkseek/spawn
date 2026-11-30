//! What `spawn loop` acts with while it leads ([`leader::Term`]'s
//! runtime): the Bridge, the Observer, and the collectors that write beside
//! the passes — the transcript archive's cost count
//! ([`cost::archive::start`]), the other sessions' cost count
//! ([`cost::sessions::start`]) and the engines' capability probe
//! ([`crate::serve::capabilities::start`]). All of it is built when the
//! loop takes the lead, with the new term's fence on every connection it
//! opens, and dropped when the loop gives the lead up: a standby starts
//! none of it.
//!
//! [`leader::Term`]: super::leader::Term

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use spawn_core::bridge::Bridge;
use spawn_core::observe::Observer;
use spawn_postgres::LoopFence;

use crate::Flags;
use crate::cost;
use crate::runtime::RelaySource;

/// A leader's runtime. Its fields drop in their order: the Bridge (its
/// queued pushes made, its worker lock released) and the Observer, then
/// the collectors' stop.
pub(super) struct Runtime {
    pub(super) bridge: Bridge,
    pub(super) observer: Observer,
    _collectors: Collectors,
}

/// What a leader's runtime is built from, read once at the loop's start.
pub(super) struct Recipe<'a> {
    pub(super) flags: &'a Flags,
    pub(super) root: Option<&'a Path>,
    pub(super) home: Option<PathBuf>,
    pub(super) prices: &'a cost::Prices,
}

impl Recipe<'_> {
    /// The runtime of the term `fence` names, its model relay from
    /// `relay`: every store this process opens from now on carries the
    /// fence (`crate::config`'s `fence_connections`), the Bridge's, the
    /// Observer's and the collectors' among them.
    pub(super) fn build(&self, fence: &LoopFence, relay: &RelaySource) -> Result<Runtime, String> {
        crate::config::fence_connections(fence);
        let (bridge, observer) = crate::runtime::runtime(self.flags, relay)?;
        Ok(Runtime {
            bridge,
            observer,
            _collectors: Collectors::start(self.root, self.home.clone(), self.prices),
        })
    }
}

/// The collectors' threads, stopped when this is dropped.
pub(super) struct Collectors {
    stop: Arc<AtomicBool>,
}

impl Collectors {
    /// Start the collectors over the workspace `root` and the account's
    /// `home`.
    pub(super) fn start(root: Option<&Path>, home: Option<PathBuf>, prices: &cost::Prices) -> Self {
        Self::over(|stop| {
            cost::archive::start(root, prices, stop);
            crate::serve::capabilities::start(stop);
            cost::sessions::start(home, root, prices, stop);
        })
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
