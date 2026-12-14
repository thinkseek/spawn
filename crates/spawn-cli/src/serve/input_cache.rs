//! Slow inputs `/api/fleet` and `/api/attention` share between their reads
//! (PR #313): the host's disk records, the newest backups and the agents'
//! label facts. Each is kept for its own time to live ([`TtlCache`]); what
//! a read may take from it is its request's ([`Freshness`]).
//!
//! - Staleness. A read the live stream asks for, a script's, a test's
//!   (any request without `Cache-Control: max-age`) is [`Freshness::Now`]:
//!   it reads the store and keeps what it read, so a page told of a new
//!   `host.disk`, `backup.*` or mission record (web/src/stream.ts
//!   `BOARD_READS`) sees it at once. Only a page's timed poll (`max-age=1`,
//!   [`Freshness::Shared`]) takes a kept input, at most its time to live
//!   old: the labels 3 s, the disk records 5 s, the backups 30 s.
//! - Order. Every load takes a generation as it begins, and what it read
//!   is kept only when no load that began later has given its value: a
//!   load that began before another never replaces what that one read,
//!   however late it ends ([`Slot::keep`]), and the reads that waited for
//!   it answer the later value instead, or read now when that one is not
//!   kept. So once a read that began after a write has given its value, no
//!   shared read sees the store from before that write.
//! - Concurrency. No lock is held while the store is read. A shared read
//!   that finds nothing young enough starts the one load of its slot
//!   ([`Flight`]) or waits for the one in flight: concurrent misses read the
//!   store once. A waiter first gives back the reader connection its
//!   request holds (`super::give_back_reader`), so the requests that wait
//!   hold none of the pool's connections; the load that runs takes its own.
//!   A read now never waits. A load that fails keeps nothing and fails the
//!   reads that waited for it; one that panics fails them too, and the next
//!   read loads again.
//! - Size. A value is kept only up to [`KEPT_BYTES_MAX`] ([`json_bytes`]): a
//!   larger one is still returned whole to the read that loaded it (and to
//!   the reads that waited for it), never kept, and the older value it
//!   would have replaced goes. An expired value goes as soon as a read sees
//!   it, so a slot holds at most one value of at most that size.
//! - Callers and targets. The three inputs are whole-store reads with no
//!   parameter, through the server's one reader login, and the answers
//!   that hold them are already shared among callers (`answers::ANSWERS`,
//!   keyed by path and query alone): no principal, role or token changes
//!   what they say. A kept value belongs to the database it was read from
//!   (`super::reader_target`): two pools of other databases, two tests'
//!   schemas, never see each other's.
//! - Tests. The clock, the target and what a waiter does first are
//!   parameters (`TtlCache::get_at`), so the tests drive the very code the
//!   server runs; nothing is bypassed under `cfg(test)`.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

/// The most one kept input may weigh ([`json_bytes`]).
pub(super) const KEPT_BYTES_MAX: usize = 1 << 20;

/// Past this many targets, the slots with nothing kept and no load running
/// are dropped (a server reads one database; its tests read many).
const TARGETS_KEPT: usize = 8;

/// What the reads that waited for a load that panicked are told.
const PANICKED: &str = "the load of a shared input panicked";

/// How old an input a read accepts, from its request
/// (`answers::accepted_age`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Freshness {
    /// Read the store now, and keep what it read for the shared reads.
    Now,
    /// A kept input no older than its cache's time to live will do.
    Shared,
}

impl Freshness {
    /// A request that accepts no shared answer reads now.
    pub(super) const fn of(accepted: Duration) -> Self {
        if accepted.is_zero() {
            Self::Now
        } else {
            Self::Shared
        }
    }
}

/// The estimated heap size of a JSON value: its strings' bytes, and a
/// fixed cost for each value and key. The production weighing uses
/// [`json_bytes_capped`] (Fix 4: the walk stops before the state lock);
/// this exact walk stays for the parity tests.
#[cfg(test)]
pub(super) fn json_bytes(value: &Value) -> usize {
    const NODE: usize = 32;
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => NODE,
        Value::String(text) => NODE + text.len(),
        Value::Array(items) => NODE + items.iter().map(json_bytes).sum::<usize>(),
        Value::Object(fields) => {
            NODE + fields
                .iter()
                .map(|(key, value)| NODE + key.len() + json_bytes(value))
                .sum::<usize>()
        }
    }
}

/// [`json_bytes`] with the walk stopped as soon as the estimate exceeds
/// `cap`: the returned weight is `cap + 1` for an over-cap value (the exact
/// size is irrelevant once the slot will not keep it), and the exact estimate
/// otherwise. The short circuit keeps the pre-lock weighing of a huge board
/// linear in `cap`, not in the whole JSON tree.
pub(super) fn json_bytes_capped(value: &Value, cap: usize) -> usize {
    let mut total = 0usize;
    if add_json_bytes(value, &mut total, cap) {
        total
    } else {
        cap.saturating_add(1)
    }
}

/// Add `value`'s estimated cost to `total`; returns `false` as soon as
/// `total` exceeds `cap` (the walk may stop).
fn add_json_bytes(value: &Value, total: &mut usize, cap: usize) -> bool {
    const NODE: usize = 32;
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => add_bytes(total, NODE, cap),
        Value::String(text) => add_bytes(total, NODE.saturating_add(text.len()), cap),
        Value::Array(items) => {
            if !add_bytes(total, NODE, cap) {
                return false;
            }
            items.iter().all(|item| add_json_bytes(item, total, cap))
        }
        Value::Object(fields) => {
            if !add_bytes(total, NODE, cap) {
                return false;
            }
            fields.iter().all(|(key, child)| {
                add_bytes(total, NODE.saturating_add(key.len()), cap)
                    && add_json_bytes(child, total, cap)
            })
        }
    }
}

/// Add `cost` to `total` with saturation; whether the total is still at most
/// `cap`.
fn add_bytes(total: &mut usize, cost: usize, cap: usize) -> bool {
    *total = total.saturating_add(cost);
    *total <= cap
}

/// One kept value (the newest load's that gave one, [`Slot::newest`]) and
/// when that load began.
struct Kept<T> {
    at: Instant,
    value: Arc<T>,
}

/// A shared load in flight, and what it gave once it ended.
struct Flight<T> {
    generation: u64,
    /// When the load's generation began (its kept value's TTL origin).
    at: Instant,
    outcome: Mutex<Option<Result<Arc<T>, String>>>,
    ended: Condvar,
}

impl<T> Flight<T> {
    fn new(generation: u64, at: Instant) -> Self {
        Self {
            generation,
            at,
            outcome: Mutex::new(None),
            ended: Condvar::new(),
        }
    }

    /// What the load gave, once it ends.
    fn wait(&self) -> Result<Arc<T>, String> {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(given) = outcome.as_ref() {
                return given.clone();
            }
            outcome = self
                .ended
                .wait(outcome)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn end(&self, given: Result<Arc<T>, String>) {
        *self.outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(given);
        self.ended.notify_all();
    }
}

/// One target's input: what is kept, the shared load in flight, and the
/// newest load that gave a value.
struct Slot<T> {
    target: u64,
    kept: Option<Kept<T>>,
    flight: Option<Arc<Flight<T>>>,
    /// The generation of the newest load that gave a value (0: none).
    newest: u64,
    /// Loads begun and not ended, shared or not.
    loading: usize,
    /// Reads parked (or about to park) on [`Slot::flight`] or on a
    /// coalesced fallback load. The count is taken in the same lock that
    /// hands out the flight, so a sweep can never remove the slot between
    /// the leader clearing its flight and the last waiter resuming.
    waiters: usize,
}

impl<T> Slot<T> {
    const fn new(target: u64) -> Self {
        Self {
            target,
            kept: None,
            flight: None,
            newest: 0,
            loading: 0,
            waiters: 0,
        }
    }

    /// Keep what load `generation`, begun `at`, read, unless a load begun
    /// after it has given its value already; a value whose precomputed
    /// `weight` is over `max_bytes` is not kept, and the older one goes
    /// with it. The weighing itself happens outside the state lock
    /// ([`Landing::end`]).
    fn keep(
        &mut self,
        (generation, at): (u64, Instant),
        value: &Arc<T>,
        weight: usize,
        max_bytes: usize,
    ) {
        if self.newest > generation {
            return;
        }
        self.newest = generation;
        self.kept = (weight <= max_bytes).then(|| Kept {
            at,
            value: Arc::clone(value),
        });
    }

    fn idle(&self) -> bool {
        self.kept.is_none() && self.flight.is_none() && self.loading == 0 && self.waiters == 0
    }
}

struct State<T> {
    /// The next load's generation.
    next: u64,
    slots: Vec<Slot<T>>,
}

impl<T> State<T> {
    /// `target`'s slot, made when it has none.
    fn slot(&mut self, target: u64) -> &mut Slot<T> {
        let index = self
            .slots
            .iter()
            .position(|slot| slot.target == target)
            .unwrap_or_else(|| {
                self.slots.push(Slot::new(target));
                self.slots.len() - 1
            });
        &mut self.slots[index]
    }

    /// A load begins: its generation.
    fn begin(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
}

/// One input per target, kept for `ttl` from when its load began, if it
/// weighs at most `max_bytes`.
pub(super) struct TtlCache<T> {
    state: Mutex<State<T>>,
    ttl: Duration,
    max_bytes: usize,
    /// Estimate a value's weight against `max_bytes`; the walker may
    /// short-circuit once the estimate passes the cap.
    weigh: fn(&T, usize) -> usize,
}

/// What a read does once it has looked at its slot: take the kept value,
/// wait for the shared load in flight, or load (a shared read's load with
/// the flight its waiters wait on).
enum Role<T> {
    Take(Arc<T>),
    Wait(Arc<Flight<T>>),
    Load(u64, Instant, Option<Arc<Flight<T>>>),
}

/// A parked waiter's decision after its flight ended and the slot was
/// rechecked at the current clock.
enum WaitDecision<T> {
    /// A newer kept value, still within its TTL.
    Take(Arc<T>),
    /// The flight's own outcome is the answer (success fresh enough, or a
    /// failure/panic the waiter must receive).
    Settle(Result<Arc<T>, String>),
    /// The newer value is expired or too large to keep (or the waited
    /// value itself aged past the TTL while the waiter resumed late):
    /// re-enter the shared decision so delayed waiters coalesce onto one
    /// fallback load.
    Fallback,
}

/// Holds one waiter's count on its slot until the handoff decision is
/// made; the count itself is incremented in the same lock that publishes
/// the flight the waiter joins.
struct WaiterHold<'a, T> {
    cache: &'a TtlCache<T>,
    target: u64,
}

impl<T> Drop for WaiterHold<'_, T> {
    fn drop(&mut self) {
        let mut state = self.cache.lock();
        let slot = state.slot(self.target);
        slot.waiters = slot.waiters.saturating_sub(1);
    }
}

impl<T> TtlCache<T> {
    pub(super) const fn new(
        ttl: Duration,
        max_bytes: usize,
        weigh: fn(&T, usize) -> usize,
    ) -> Self {
        Self {
            state: Mutex::new(State {
                next: 0,
                slots: Vec::new(),
            }),
            ttl,
            max_bytes,
            weigh,
        }
    }

    /// The input as `freshness` accepts it, of the database this thread
    /// reads (`super::reader_target`), `load`ed when need be.
    pub(super) fn get(
        &self,
        freshness: Freshness,
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        self.get_at(
            super::reader_target(),
            freshness,
            Instant::now,
            super::give_back_reader,
            load,
        )
    }

    /// [`Self::get`] for `target` on the clock `now`; a shared read that
    /// waits for another's load runs `before_wait` first.
    fn get_at(
        &self,
        target: u64,
        freshness: Freshness,
        now: impl Fn() -> Instant,
        before_wait: impl FnOnce(),
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        match freshness {
            // A read now always loads its own generation: it never waits and
            // never joins a flight.
            Freshness::Now => {
                let (generation, at) = {
                    let mut state = self.lock();
                    let at = now();
                    self.sweep(&mut state, target, at);
                    self.drop_expired(state.slot(target), at);
                    let generation = state.begin();
                    state.slot(target).loading += 1;
                    (generation, at)
                };
                self.load(target, (generation, at), None, load)
            }
            Freshness::Shared => self.shared_read(target, now, before_wait, load),
        }
    }

    /// The shared (timed-poll) decision loop. Each iteration takes a young
    /// kept value, joins the flight in flight (counting itself as a waiter
    /// for the slot's lifetime), or leads the one load. After a wait the
    /// clock is rechecked at handoff; a fallback re-enters this loop so
    /// every delayed waiter coalesces onto one fallback load instead of
    /// each reading the store.
    fn shared_read(
        &self,
        target: u64,
        now: impl Fn() -> Instant,
        before_wait: impl FnOnce(),
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        let mut before_wait = Some(before_wait);
        loop {
            let role = {
                let mut state = self.lock();
                let at = now();
                self.sweep(&mut state, target, at);
                self.drop_expired(state.slot(target), at);
                // Copy the decision facts out under short-lived borrows so
                // the leader can advance the state's generation counter
                // without holding a `Slot` borrow across it.
                let has_kept = state.slot(target).kept.is_some();
                let flight = state.slot(target).flight.clone();
                if has_kept {
                    let kept = state.slot(target).kept.as_ref().expect("has_kept");
                    Role::Take(Arc::clone(&kept.value))
                } else if let Some(flight) = flight {
                    // The waiter count and the flight handout happen in one
                    // lock step: a sweep can never see the slot as idle in
                    // the window after the leader clears its flight.
                    state.slot(target).waiters += 1;
                    Role::Wait(flight)
                } else {
                    let generation = state.begin();
                    let flight = Arc::new(Flight::new(generation, at));
                    let slot = state.slot(target);
                    slot.flight = Some(Arc::clone(&flight));
                    slot.loading += 1;
                    Role::Load(generation, at, Some(flight))
                }
            };
            match role {
                Role::Take(value) => return Ok(value),
                Role::Load(generation, at, flight) => {
                    return self.load(target, (generation, at), flight, load);
                }
                Role::Wait(flight) => {
                    // The count was already incremented above; the hold only
                    // releases it when this handoff is done.
                    let hold = WaiterHold {
                        cache: self,
                        target,
                    };
                    if let Some(before) = before_wait.take() {
                        before();
                    }
                    let given = flight.wait();
                    let decision = self.handoff(target, now(), &flight, given);
                    drop(hold);
                    match decision {
                        WaitDecision::Take(value) => return Ok(value),
                        WaitDecision::Settle(given) => return given,
                        // The handoff says this waiter must join a fresh
                        // coalesced load; the match is the loop tail, so an
                        // empty arm falls through to the next `shared_read`.
                        WaitDecision::Fallback => {}
                    }
                }
            }
        }
    }

    /// A resumed waiter's decision against its slot at `at` (the current
    /// clock): aged kept values go first; a newer kept value is answered;
    /// the waited flight's own outcome settles when it is still valid (a
    /// fresh oversized value is still the waiters' whole answer, and a
    /// failure or panic is always propagated); otherwise the read falls
    /// back through [`Self::shared_read`]'s coalescing loop.
    fn handoff(
        &self,
        target: u64,
        at: Instant,
        flight: &Flight<T>,
        given: Result<Arc<T>, String>,
    ) -> WaitDecision<T> {
        let mut state = self.lock();
        let slot = state.slot(target);
        self.drop_expired(slot, at);
        if slot.newest > flight.generation {
            return match &slot.kept {
                Some(kept) => WaitDecision::Take(Arc::clone(&kept.value)),
                None => WaitDecision::Fallback,
            };
        }
        if given.is_ok() && at.saturating_duration_since(flight.at) >= self.ttl {
            return WaitDecision::Fallback;
        }
        WaitDecision::Settle(given)
    }

    /// Run `load`, begun as `begun` (its generation and time), no lock held,
    /// then keep and hand on what it gave ([`Landing`]).
    fn load(
        &self,
        target: u64,
        begun: (u64, Instant),
        flight: Option<Arc<Flight<T>>>,
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        let landing = Landing {
            cache: self,
            target,
            begun,
            flight,
            landed: false,
        };
        landing.land(load().map(Arc::new))
    }

    /// Before a new target's slot is made, past [`TARGETS_KEPT`] slots: the
    /// values expired at `at` go, and the slots left idle with them.
    fn sweep(&self, state: &mut State<T>, target: u64, at: Instant) {
        if state.slots.len() < TARGETS_KEPT || state.slots.iter().any(|slot| slot.target == target)
        {
            return;
        }
        for slot in &mut state.slots {
            self.drop_expired(slot, at);
        }
        state.slots.retain(|slot| !slot.idle());
    }

    /// Drop `slot`'s value once it is `ttl` old at `at`.
    fn drop_expired(&self, slot: &mut Slot<T>, at: Instant) {
        if slot
            .kept
            .as_ref()
            .is_some_and(|kept| at.saturating_duration_since(kept.at) >= self.ttl)
        {
            slot.kept = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A load's end: what it read is kept (newer, and small enough) and handed
/// to the reads that waited for it, a panic's too.
struct Landing<'a, T> {
    cache: &'a TtlCache<T>,
    target: u64,
    begun: (u64, Instant),
    flight: Option<Arc<Flight<T>>>,
    landed: bool,
}

impl<T> Landing<'_, T> {
    fn land(mut self, given: Result<Arc<T>, String>) -> Result<Arc<T>, String> {
        self.landed = true;
        self.end(&given);
        given
    }

    fn end(&self, given: &Result<Arc<T>, String>) {
        // Size the value BEFORE the state lock: the recursive JSON walk (and
        // its cap short-circuit) must not run under the mutex that every
        // read's decision takes.
        let weight = given
            .as_ref()
            .ok()
            .map(|value| (self.cache.weigh)(value.as_ref(), self.cache.max_bytes));
        {
            let mut state = self.cache.lock();
            let slot = state.slot(self.target);
            slot.loading = slot.loading.saturating_sub(1);
            if let (Ok(value), Some(weight)) = (given, weight) {
                slot.keep(self.begun, value, weight, self.cache.max_bytes);
            }
            if let Some(flight) = &self.flight
                && slot
                    .flight
                    .as_ref()
                    .is_some_and(|mine| Arc::ptr_eq(mine, flight))
            {
                slot.flight = None;
            }
        }
        if let Some(flight) = &self.flight {
            flight.end(given.clone());
        }
    }
}

impl<T> Drop for Landing<'_, T> {
    fn drop(&mut self) {
        if !self.landed {
            self.end(&Err(PANICKED.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::{Freshness, KEPT_BYTES_MAX, TARGETS_KEPT, TtlCache, json_bytes, json_bytes_capped};

    const TTL: Duration = Duration::from_secs(5);

    #[test]
    fn ttl_cache_freshness_coalescing_eviction_and_size_cap() {
        let v = json!({"a": "hello", "b": [1, 2, 3]});
        let sz = json_bytes(&v);
        assert!(sz > 0 && sz < KEPT_BYTES_MAX);
        assert_eq!(json_bytes_capped(&v, sz + 16), sz);

        let cache = Arc::new(TtlCache::new(TTL, 64, |v: &usize, _| *v));
        let loads = Arc::new(AtomicUsize::new(0));
        let start = Instant::now();
        let v1 = cache
            .get_at(
                1,
                Freshness::Shared,
                || start,
                || {},
                || {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(10usize)
                },
            )
            .unwrap();
        let v2 = cache
            .get_at(
                1,
                Freshness::Shared,
                || start + Duration::from_secs(1),
                || {},
                || {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(20usize)
                },
            )
            .unwrap();
        assert_eq!((*v1, *v2, loads.load(Ordering::SeqCst)), (10, 10, 1));

        let v3 = cache
            .get_at(
                1,
                Freshness::Now,
                || start + Duration::from_secs(2),
                || {},
                || Ok(30usize),
            )
            .unwrap();
        assert_eq!(*v3, 30);
        assert!(
            cache
                .get_at(2, Freshness::Shared, || start, || {}, || Err("boom".into()))
                .is_err()
        );

        let big = cache
            .get_at(3, Freshness::Shared, || start, || {}, || Ok(100usize))
            .unwrap();
        assert_eq!(*big, 100);

        let bar = Arc::new(Barrier::new(2));
        let c_loads = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (c, b, l) = (Arc::clone(&cache), Arc::clone(&bar), Arc::clone(&c_loads));
                std::thread::spawn(move || {
                    b.wait();
                    *c.get_at(
                        99,
                        Freshness::Shared,
                        || start,
                        || {},
                        || {
                            l.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(20));
                            Ok(7usize)
                        },
                    )
                    .unwrap()
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), 7);
        }
        assert_eq!(c_loads.load(Ordering::SeqCst), 1);

        for t in 100..(100 + TARGETS_KEPT as u64 + 8) {
            let _ = cache.get_at(
                t,
                Freshness::Shared,
                || start + Duration::from_secs(t),
                || {},
                || Ok(1usize),
            );
        }
    }
}
