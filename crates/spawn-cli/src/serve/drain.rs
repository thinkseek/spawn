//! Graceful drain and signal watching for `spawn serve` and its `--ipc` core.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGUSR1};
use spawn_host::systemd::{Notice, Notify};

use super::STATEMENT_TIMEOUT;
use super::reload::Reloader;
use super::stream::Hub;
use super::transport::{BoundServer, Drainer};

pub(super) const GRACE: Duration = STATEMENT_TIMEOUT;
const LOOK: Duration = Duration::from_millis(100);

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Signal {
    Stop,
    Reload,
}

#[derive(Clone)]
pub(super) struct Signals {
    stop: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
}

impl Signals {
    pub(super) fn register() -> Result<Self, String> {
        let signals = Self::unregistered();
        let said = |error: std::io::Error| format!("serve: signal handlers: {error}");
        for signal in [SIGTERM, SIGINT, SIGUSR1] {
            signal_hook::flag::register_conditional_shutdown(signal, 1, Arc::clone(&signals.stop))
                .map_err(said)?;
            signal_hook::flag::register(signal, Arc::clone(&signals.stop)).map_err(said)?;
        }
        signal_hook::flag::register(SIGHUP, Arc::clone(&signals.reload)).map_err(said)?;
        Ok(signals)
    }

    pub(super) fn unregistered() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            reload: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn stop(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    #[cfg(test)]
    pub(super) fn raise(&self, signal: Signal) {
        match signal {
            Signal::Stop => self.stop.store(true, Ordering::Release),
            Signal::Reload => self.reload.store(true, Ordering::Release),
        }
    }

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

    pub(super) fn wait_stop(&self) {
        while !self.stop.load(Ordering::Acquire) {
            std::thread::sleep(LOOK);
        }
    }
}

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

pub(super) struct Drain {
    state: Mutex<State>,
    asked: Condvar,
}

enum State {
    Serving(Option<Drainer>),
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

    pub(super) fn watch(&self, door: Drainer) {
        match &mut *self.state() {
            State::Serving(serving) => *serving = Some(door),
            State::Asked => door.drain(GRACE),
        }
    }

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

    pub(super) fn asked(&self) -> bool {
        matches!(*self.state(), State::Asked)
    }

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
