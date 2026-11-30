//! How `spawn serve` and its `--ipc` core stop and reload in place
//! (deploy/systemd/README.md): SIGTERM or SIGINT drains, SIGHUP reloads
//! ([`super::reload`]).
//!
//! The handlers only set flags (`signal_hook::flag`); two threads look at
//! them: `serve-signals` waits for the stop ([`Signals::wait_stop`]) and
//! begins the drain, `serve-reload` takes each SIGHUP
//! ([`Signals::next_reload`]) and reloads. A reload reads a file, which can
//! stall; on its own thread it never holds the drain back. A second
//! SIGTERM or SIGINT while the first drains exits at once (1), so a person
//! at a terminal is never held for the grace.
//!
//! A drain ([`Drain::begin`]) ends every stream with `event: restart`
//! ([`super::stream::Hub::close_all`]), so its page comes back with its
//! `Last-Event-ID`; stops taking clients (under socket activation systemd's
//! copy of the socket keeps the queue, so a connection made meanwhile waits
//! for the next serve and none is refused); passes on the answers under
//! way for at most [`GRACE`]; and serve exits 0. The `--ipc` core reads the
//! stop flag in its own accept loop and waits for its requests the same
//! way. Tests set the flags themselves ([`Signals::unregistered`]): a real
//! handler would take the SIGTERM the `spawn loop` tests raise in this same
//! binary.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use spawn_host::systemd::{Notice, Notify};

use super::STATEMENT_TIMEOUT;
use super::reload::Reloader;
use super::stream::Hub;
use super::transport::{BoundServer, Drainer};

/// The longest the answers under way are waited for once a drain begins:
/// the longest one dashboard statement runs. Its unit's `TimeoutStopSec=`
/// (20 s) is longer, so systemd never kills a drain that keeps to it.
pub(super) const GRACE: Duration = STATEMENT_TIMEOUT;

/// How often `serve-signals` and `serve-reload` look at their flags.
const LOOK: Duration = Duration::from_millis(100);

/// What a signal asks: a test raises it itself ([`Signals::raise`]).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Signal {
    /// SIGTERM or SIGINT: drain, then exit.
    Stop,
    /// SIGHUP: read the configuration again.
    Reload,
}

/// The flags the handlers set.
#[derive(Clone)]
pub(super) struct Signals {
    stop: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
}

impl Signals {
    /// SIGTERM and SIGINT set the stop flag (once it is set, either exits at
    /// once), SIGHUP the reload flag.
    pub(super) fn register() -> Result<Self, String> {
        let signals = Self::unregistered();
        let said = |error: std::io::Error| format!("serve: signal handlers: {error}");
        for signal in [SIGTERM, SIGINT] {
            // Registered first, so it runs first: it sees the flag as the
            // previous signal left it.
            signal_hook::flag::register_conditional_shutdown(signal, 1, Arc::clone(&signals.stop))
                .map_err(said)?;
            signal_hook::flag::register(signal, Arc::clone(&signals.stop)).map_err(said)?;
        }
        signal_hook::flag::register(SIGHUP, Arc::clone(&signals.reload)).map_err(said)?;
        Ok(signals)
    }

    /// Flags no handler sets: [`Signals::register`]'s before it registers,
    /// and a test's, which sets them itself.
    pub(super) fn unregistered() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            reload: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The stop flag, for a loop that looks at it itself (the `--ipc`
    /// core's accept loop and connections).
    pub(super) fn stop(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Set a flag as its signal would.
    #[cfg(test)]
    pub(super) fn raise(&self, signal: Signal) {
        match signal {
            Signal::Stop => self.stop.store(true, Ordering::Release),
            Signal::Reload => self.reload.store(true, Ordering::Release),
        }
    }

    /// Wait for the next reload: true once one is taken (cleared, so two
    /// SIGHUPs before one look are one reload), false once a stop is asked.
    /// A stop wins over a reload and stays set.
    pub(super) fn next_reload(&self) -> bool {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return false;
            }
            if self.reload.swap(false, Ordering::AcqRel) {
                return true;
            }
            std::thread::sleep(LOOK);
        }
    }

    /// Wait for a stop.
    pub(super) fn wait_stop(&self) {
        while !self.stop.load(Ordering::Acquire) {
            std::thread::sleep(LOOK);
        }
    }
}

/// Answer `signals` on threads of their own (module doc): on
/// `serve-reload` each SIGHUP reloads through `reloader` until a stop; on
/// `serve-signals` the first stop says so and calls `stop`, however long a
/// reload takes. `who` names the process in the journal.
pub(super) fn watch(
    who: &'static str,
    signals: Signals,
    mut reloader: Reloader,
    notify: Notify,
    stop: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let (reloads, told) = (signals.clone(), notify.clone());
    std::thread::Builder::new()
        .name("serve-reload".to_string())
        .spawn(move || {
            while reloads.next_reload() {
                reloader.hangup(who, &told, &crate::config::process_env_for_config);
            }
        })
        .map_err(|error| format!("{who}: no thread for reloads: {error}"))?;
    std::thread::Builder::new()
        .name("serve-signals".to_string())
        .spawn(move || {
            signals.wait_stop();
            let words = format!(
                "draining: streams told to come back, answers under way given at most {}s",
                GRACE.as_secs()
            );
            eprintln!("{who}: {words}");
            notify.tell(Notice::Stopping(&words));
            stop();
        })
        .map(drop)
        .map_err(|error| format!("{who}: no thread for signals: {error}"))
}

/// One serve's drain: asked once, and applied to the door serving then and
/// to any listened on after it (a listener that stops is listened on
/// again, [`super::keep_listening`]).
pub(super) struct Drain {
    state: Mutex<State>,
    /// The drain asked ([`Drain::wait_asked`]).
    asked: Condvar,
}

/// Where a [`Drain`] is.
enum State {
    /// Not asked: the door serving now, once one is.
    Serving(Option<Drainer>),
    /// Asked: each door is drained as it comes.
    Asked,
}

impl Drain {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State::Serving(None)),
            asked: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Serve `door` under this drain: drained at once if the drain was asked
    /// already.
    pub(super) fn watch(&self, door: Drainer) {
        match &mut *self.state() {
            State::Serving(serving) => *serving = Some(door),
            State::Asked => door.drain(GRACE),
        }
    }

    /// The next door, `open`ed and served under this drain, or none once
    /// the drain is asked: `open` runs under the drain's lock, so no door
    /// opens after it is asked, not even for a moment.
    pub(super) fn open(
        &self,
        open: impl FnOnce() -> Result<BoundServer, String>,
    ) -> Result<Option<BoundServer>, String> {
        match &mut *self.state() {
            State::Serving(serving) => {
                let server = open()?;
                *serving = Some(server.drainer());
                Ok(Some(server))
            }
            State::Asked => Ok(None),
        }
    }

    /// Begin the drain (module doc): `hub`'s streams told `event: restart`,
    /// then the door serving drained.
    pub(super) fn begin(&self, hub: Option<&Hub>) {
        if let Some(hub) = hub {
            hub.close_all();
        }
        let mut state = self.state();
        if let State::Serving(Some(door)) = std::mem::replace(&mut *state, State::Asked) {
            door.drain(GRACE);
        }
        self.asked.notify_all();
    }

    /// Whether the drain was asked: a listener that stopped then is not
    /// listened on again, and serve exits 0.
    pub(super) fn asked(&self) -> bool {
        matches!(*self.state(), State::Asked)
    }

    /// Wait at most `pause` for the drain to be asked, woken as it is;
    /// whether it was.
    pub(super) fn wait_asked(&self, pause: Duration) -> bool {
        let (state, _) = self
            .asked
            .wait_timeout_while(self.state(), pause, |state| {
                matches!(state, State::Serving(_))
            })
            .unwrap_or_else(PoisonError::into_inner);
        matches!(*state, State::Asked)
    }
}

#[cfg(test)]
mod tests;
