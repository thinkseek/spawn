//! Request admission and graceful drain wait for the `--ipc` core.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub(super) const MAX_IPC_CONNECTIONS: usize = 128;

#[derive(Default)]
pub(super) struct Admissions {
    answering: Mutex<usize>,
    idle: Condvar,
    connections: AtomicUsize,
}

pub(super) struct Answering(Arc<Admissions>);
pub(super) struct ConnectionLease(Arc<Admissions>);

impl Admissions {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.answering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn connect(admissions: &Arc<Self>) -> Option<ConnectionLease> {
        let previous = admissions.connections.fetch_add(1, Ordering::AcqRel);
        if previous >= MAX_IPC_CONNECTIONS {
            admissions.connections.fetch_sub(1, Ordering::AcqRel);
            None
        } else {
            Some(ConnectionLease(Arc::clone(admissions)))
        }
    }

    pub(super) fn owe(admissions: &Arc<Self>) -> Answering {
        *admissions.count() += 1;
        Answering(Arc::clone(admissions))
    }

    pub(super) fn admit(admissions: &Arc<Self>, stop: &AtomicBool) -> Option<Answering> {
        let mut answering = admissions.count();
        if stop.load(Ordering::Acquire) {
            return None;
        }
        *answering += 1;
        Some(Answering(Arc::clone(admissions)))
    }

    pub(super) fn wait_idle(&self, grace: Duration) -> bool {
        let until = Instant::now() + grace;
        let mut answering = self.count();
        while *answering > 0 {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            answering = self
                .idle
                .wait_timeout(answering, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        let mut answering = self.0.count();
        *answering = answering.saturating_sub(1);
        if *answering == 0 {
            self.0.idle.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::Admissions;

    /// A client taken is owed its answer even after the stop; a later
    /// request is not admitted once the stop is asked; and the wait sees
    /// the owed one until its answer is written.
    #[test]
    fn a_client_taken_is_owed_its_answer_and_nothing_later_is_admitted() {
        let admissions = Arc::new(Admissions::default());
        let stop = AtomicBool::new(false);
        let kept = Admissions::admit(&admissions, &stop).expect("before the stop");
        drop(kept);
        let owed = Admissions::owe(&admissions);
        stop.store(true, Ordering::Release);
        assert!(
            Admissions::admit(&admissions, &stop).is_none(),
            "no later request after the stop"
        );
        assert!(
            !admissions.wait_idle(Duration::from_millis(50)),
            "the owed answer is waited for"
        );
        let answered = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(owed);
        });
        let began = Instant::now();
        assert!(admissions.wait_idle(Duration::from_secs(10)));
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "woken by the last answer, not by the grace: {:?}",
            began.elapsed()
        );
        answered.join().expect("no panic");
    }

    /// Admission and the wait share one lock: a connection admitting
    /// requests as fast as it can while the stop is asked and waited on
    /// gets none admitted after the wait has seen nothing under way.
    #[test]
    fn nothing_is_admitted_after_the_wait_saw_nothing_under_way() {
        for _ in 0..50 {
            let admissions = Arc::new(Admissions::default());
            let stop = Arc::new(AtomicBool::new(false));
            let seen_idle = Arc::new(AtomicBool::new(false));
            let (racing, flag, seen) = (
                Arc::clone(&admissions),
                Arc::clone(&stop),
                Arc::clone(&seen_idle),
            );
            let connection = std::thread::spawn(move || {
                let mut late = false;
                while let Some(answering) = Admissions::admit(&racing, &flag) {
                    late |= seen.load(Ordering::Acquire);
                    std::thread::sleep(Duration::from_micros(50));
                    drop(answering);
                }
                late
            });
            std::thread::sleep(Duration::from_millis(1));
            stop.store(true, Ordering::Release);
            assert!(admissions.wait_idle(Duration::from_secs(5)));
            seen_idle.store(true, Ordering::Release);
            assert!(
                !connection.join().expect("no panic"),
                "a request admitted after the wait saw none"
            );
        }
    }
}
