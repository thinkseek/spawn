//! This thread's stop and halt: an owner's urgent landing stops its gates
//! ([`stop_with`]); a drain past its bound halts them ([`Halt`]).

use super::failure::GateFailure;
use super::private_dir::remove_held;
use std::process::{Command, Stdio};

pub(super) fn check_stop_or_halt() -> Result<(), GateFailure> {
    if this_halt().is_some_and(|halt| halt.halted()) {
        park_for_good();
    }
    if stopped() {
        return Err(GateFailure::Aborted {
            reason: STOPPED.to_string(),
            log: String::new(),
        });
    }
    Ok(())
}

thread_local! {
    /// This thread's stop: set ([`stop_with`]) on a judging's thread, so an
    /// owner's urgent landing (design-owner-push-between-gates.md, D2) can
    /// stop the gate it runs, and any gate it would start after.
    static STOP: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// The reason of the abort a stopped gate ends with ([`stop_with`]).
pub(crate) const STOPPED: &str = "the gate was stopped (an owner's urgent landing)";

/// Every gate this thread runs from now on is stopped (its group killed,
/// [`GateFailure::Aborted`] with [`STOPPED`]) once `flag` is set; a gate
/// it would start after that does not start.
pub(crate) fn stop_with(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    STOP.with(|stop| *stop.borrow_mut() = Some(flag));
}

thread_local! {
    /// This thread's halt: set ([`halt_with`]) on a judging's thread, so an
    /// integrator whose drain reached its bound can stop the gate it runs
    /// and record nothing for it ([`Halt`]).
    static HALT: std::cell::RefCell<Option<std::sync::Arc<Halt>>> =
        const { std::cell::RefCell::new(None) };
}

/// The halt of one judging's gates, for a drain past its bound
/// (`spawn integrate`, `SPAWN_INTEGRATE_DRAIN_SECS`). Unlike a stop, a
/// halted gate gives no outcome at all: its process group is killed (as a
/// gate past its time limit is), and the thread that ran it never returns
/// from [`run_bounded`](super::bounded::run_bounded), so nothing is recorded for it; the integrator
/// exits right after. A gate that thread would start after the halt does
/// not start, and the thread parks the same way.
#[derive(Debug, Default)]
pub(crate) struct Halt {
    flag: std::sync::atomic::AtomicBool,
    /// The process group of the gate running now, if one does: whoever
    /// sees the flag first under this lock kills it.
    group: std::sync::Mutex<Option<u32>>,
}

impl Halt {
    /// Halt the gates: the one running now has its whole group killed
    /// before this returns, and none starts after.
    pub(crate) fn halt(&self) {
        let group = self
            .group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(group) = *group {
            kill_group(group);
        }
    }

    pub(super) fn halted(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Note the gate's group (None once it is over); true when the halt
    /// came first, and the caller kills it.
    pub(super) fn note(&self, group: Option<u32>) -> bool {
        let mut slot = self
            .group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = group;
        self.halted()
    }
}

/// Every gate this thread runs from now on is halted with `halt`
/// ([`Halt::halt`]).
pub(crate) fn halt_with(halt: std::sync::Arc<Halt>) {
    HALT.with(|slot| *slot.borrow_mut() = Some(halt));
}

/// This thread's halt, if one is set.
pub(super) fn this_halt() -> Option<std::sync::Arc<Halt>> {
    HALT.with(|slot| slot.borrow().clone())
}

/// A halted judging's thread waits here for the process to end: it never
/// returns, so it records nothing. Its gate's private directory is removed
/// first (its group is killed already, and nothing reads the directory
/// after), so a halted integrator leaves none in its TMPDIR.
pub(super) fn park_for_good() -> ! {
    remove_held();
    loop {
        std::thread::park();
    }
}

/// A halted gate: its whole group killed, its leader reaped, and its
/// thread parked for good.
pub(super) fn halt_child(child: &mut std::process::Child, group: u32) -> ! {
    kill_group(group);
    let _ = child.kill();
    let _ = child.wait();
    park_for_good()
}

pub(super) fn kill_group(group: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{group}")])
        .stderr(Stdio::null())
        .status();
}

/// Whether this thread's gates are to stop.
pub(super) fn stopped() -> bool {
    STOP.with(|stop| {
        stop.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    })
}
