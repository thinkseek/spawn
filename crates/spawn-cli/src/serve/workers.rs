//! `spawn serve`'s fixed request workers and the bounded queue in front of
//! them, and how they stop: within the same deadline as the door that fed
//! them ([`super::transport::BoundServer::stopped_by`]).
//!
//! Once its listener stops, the door has passed on the answers under way
//! for at most its grace and closed every client. A request still queued
//! then has no client to answer: it is dropped, never dispatched, and no
//! worker takes another item once the queue is closed. A handler already
//! running is waited for only until the deadline; one still running then
//! is left to finish on its own (or to the process's exit after a drain),
//! so serve's exit stays inside its unit's `TimeoutStopSec=`.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

/// `count` threads, each answering the next queued item with one handler,
/// and a queue of at most `queue_cap` items beyond the ones under way.
pub(super) struct Workers<T> {
    shared: Arc<Shared<T>>,
    threads: Vec<JoinHandle<()>>,
}

struct Shared<T> {
    /// Items under way and queued, at most.
    outstanding: usize,
    state: Mutex<State<T>>,
    /// An item queued, or the queue closed.
    work: Condvar,
    /// No item under way any more.
    idle: Condvar,
}

struct State<T> {
    queue: VecDeque<T>,
    active: usize,
    closed: bool,
}

impl<T: Send + 'static> Workers<T> {
    /// Start `count` threads named `name-<n>`, each calling `handle` on the
    /// items it takes. A thread that cannot be started is said and not
    /// counted.
    pub(super) fn start(
        count: usize,
        queue_cap: usize,
        name: &str,
        handle: impl Fn(T) + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            outstanding: count.saturating_add(queue_cap),
            state: Mutex::new(State {
                queue: VecDeque::new(),
                active: 0,
                closed: false,
            }),
            work: Condvar::new(),
            idle: Condvar::new(),
        });
        let handle = Arc::new(handle);
        let threads = (0..count)
            .filter_map(|index| {
                let (shared, handle) = (Arc::clone(&shared), Arc::clone(&handle));
                std::thread::Builder::new()
                    .name(format!("{name}-{index}"))
                    .spawn(move || shared.work_on(&*handle))
                    .inspect_err(|error| eprintln!("serve: no thread for {name}-{index}: {error}"))
                    .ok()
            })
            .collect();
        Self { shared, threads }
    }

    /// Queue `item`, or give it back when every worker is busy and the
    /// queue full (or no worker started, or the queue is closed): the
    /// caller answers it 503.
    pub(super) fn offer(&self, item: T) -> Result<(), T> {
        let mut state = self.shared.lock();
        if self.threads.is_empty()
            || state.closed
            || state.active + state.queue.len() >= self.shared.outstanding
        {
            return Err(item);
        }
        state.queue.push_back(item);
        drop(state);
        self.shared.work.notify_one();
        Ok(())
    }

    /// Close the queue (module doc): the items queued are dropped, never
    /// handled, and the handlers under way are waited for until `deadline`.
    /// Whether none was still under way then (each worker then joined).
    pub(super) fn close_by(self, deadline: Instant) -> bool {
        let queued = {
            let mut state = self.shared.lock();
            state.closed = true;
            std::mem::take(&mut state.queue)
        };
        self.shared.work.notify_all();
        drop(queued);
        let mut state = self.shared.lock();
        while state.active > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .shared
                .idle
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        for thread in self.threads {
            let _ = thread.join();
        }
        true
    }
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One worker's life: the next item while the queue is open, never one
    /// after it is closed.
    fn work_on(&self, handle: &(impl Fn(T) + ?Sized)) {
        loop {
            let item = {
                let mut state = self.lock();
                loop {
                    if state.closed {
                        return;
                    }
                    if let Some(item) = state.queue.pop_front() {
                        state.active += 1;
                        break item;
                    }
                    state = self
                        .work
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            handle(item);
            let mut state = self.lock();
            state.active -= 1;
            if state.active == 0 {
                self.idle.notify_all();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::Workers;

    /// A drain with a handler held and requests queued behind it: closing
    /// dispatches none of the queued ones (they are dropped), and waits for
    /// the held one only until the deadline.
    #[test]
    fn a_close_dispatches_nothing_queued_and_waits_for_a_held_handler_until_its_deadline() {
        let (entered, started) = mpsc::channel::<u32>();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let handled = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&handled);
        let workers = Workers::start(1, 4, "test-held", move |item: u32| {
            counted.fetch_add(1, Ordering::AcqRel);
            entered.send(item).ok();
            if item == 0 {
                let _ = released
                    .lock()
                    .map(|released| released.recv_timeout(Duration::from_secs(10)));
            }
        });
        workers.offer(0).expect("the held one");
        assert_eq!(started.recv_timeout(Duration::from_secs(5)), Ok(0));
        for queued in 1..=3 {
            workers.offer(queued).expect("queued behind it");
        }
        let began = Instant::now();
        assert!(
            !workers.close_by(Instant::now() + Duration::from_millis(200)),
            "the held handler is still under way at the deadline"
        );
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "{:?}",
            began.elapsed()
        );
        release.send(()).ok();
        // The held handler ends; no queued request is dispatched after it.
        assert_eq!(
            started.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "no handler started after the close"
        );
        assert_eq!(handled.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_close_with_nothing_under_way_joins_every_worker() {
        let handled = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&handled);
        let workers = Workers::start(2, 0, "test-idle", move |_: u32| {
            counted.fetch_add(1, Ordering::AcqRel);
        });
        workers.offer(1).expect("a worker is free");
        let until = Instant::now() + Duration::from_secs(5);
        while handled.load(Ordering::Acquire) < 1 {
            assert!(Instant::now() < until, "handled");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(workers.close_by(Instant::now() + Duration::from_secs(5)));
    }

    #[test]
    fn past_the_workers_and_the_queue_an_item_is_given_back() {
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let workers = Workers::start(1, 1, "test-full", move |_: u32| {
            let _ = released
                .lock()
                .map(|released| released.recv_timeout(Duration::from_secs(10)));
        });
        workers.offer(1).expect("under way");
        // The one worker takes it; the next waits in the queue.
        let until = Instant::now() + Duration::from_secs(5);
        while workers.shared.lock().active < 1 {
            assert!(Instant::now() < until, "taken");
            std::thread::sleep(Duration::from_millis(5));
        }
        workers.offer(2).expect("queued");
        assert_eq!(workers.offer(3), Err(3), "full: given back for a 503");
        let none = Workers::start(0, 8, "test-none", |_: u32| {});
        assert_eq!(none.offer(4), Err(4), "no worker: given back");
        release.send(()).ok();
        assert!(workers.close_by(Instant::now() + Duration::from_secs(5)));
    }
}
