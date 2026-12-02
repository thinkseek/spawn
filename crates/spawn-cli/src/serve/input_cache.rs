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
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::{Freshness, KEPT_BYTES_MAX, TARGETS_KEPT, TtlCache, json_bytes, json_bytes_capped};

    const TTL: Duration = Duration::from_secs(5);
    const TARGET: u64 = 7;

    /// Every value weighs one byte, whatever the cap.
    const fn one<T>(_: &T, _cap: usize) -> usize {
        1
    }

    fn cache<T>() -> TtlCache<T> {
        TtlCache::new(TTL, 1, one::<T>)
    }

    /// A clock the test moves.
    struct Clock {
        start: Instant,
        offset: Cell<Duration>,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                offset: Cell::new(Duration::ZERO),
            }
        }

        fn now(&self) -> Instant {
            self.start + self.offset.get()
        }

        fn advance(&self, by: Duration) {
            self.offset.set(self.offset.get() + by);
        }
    }

    /// A read of `TARGET` on the real clock, waiting with nothing to give back.
    fn read<T>(
        cache: &TtlCache<T>,
        freshness: Freshness,
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String>
    where
        T: Clone,
    {
        cache
            .get_at(TARGET, freshness, Instant::now, || {}, load)
            .map(|value| (*value).clone())
    }

    #[test]
    fn freshness_follows_the_requests_accepted_age() {
        assert_eq!(Freshness::of(Duration::ZERO), Freshness::Now);
        assert_eq!(Freshness::of(Duration::from_secs(1)), Freshness::Shared);
    }

    #[test]
    fn a_shared_read_takes_a_kept_input_until_its_ttl_and_then_loads() {
        let cache = cache();
        let clock = Clock::new();
        let loads = Cell::new(0_u32);
        let load = || {
            loads.set(loads.get() + 1);
            Ok(loads.get())
        };
        let shared = || {
            cache
                .get_at(TARGET, Freshness::Shared, || clock.now(), || {}, load)
                .map(|value| *value)
        };
        assert_eq!(shared(), Ok(1));
        clock.advance(
            TTL.checked_sub(Duration::from_millis(1))
                .expect("the ttl is longer than 1 ms"),
        );
        assert_eq!(shared(), Ok(1), "kept within its ttl");
        clock.advance(Duration::from_millis(1));
        assert_eq!(shared(), Ok(2), "loaded again at its ttl");
        assert_eq!(loads.get(), 2);
    }

    #[test]
    fn a_read_now_always_loads_and_the_shared_reads_then_see_its_value() {
        let cache = cache();
        assert_eq!(read(&cache, Freshness::Shared, || Ok("old")), Ok("old"));
        // A live-stream read right after a write: the store as it is now,
        // never the kept value.
        assert_eq!(read(&cache, Freshness::Now, || Ok("new")), Ok("new"));
        assert_eq!(
            read(&cache, Freshness::Shared, || Err("not loaded".to_string())),
            Ok("new"),
            "a shared read takes what the fresh read kept"
        );
    }

    #[test]
    fn a_failed_load_keeps_nothing() {
        let cache = cache();
        assert_eq!(
            read(&cache, Freshness::Shared, || Err::<u32, _>(
                "down".to_string()
            )),
            Err("down".to_string())
        );
        assert_eq!(read(&cache, Freshness::Shared, || Ok(7)), Ok(7));
        assert_eq!(
            read(&cache, Freshness::Now, || Err::<u32, _>("down".to_string())),
            Err("down".to_string())
        );
        assert_eq!(
            read(&cache, Freshness::Shared, || Ok(8)),
            Ok(7),
            "still the kept 7"
        );
    }

    /// The review's overlap (PR #313 round 3): a shared load that read
    /// backup A is paused; a read now returns backup B; the shared load
    /// ends. Every shared read after it sees B, never A again.
    #[test]
    fn a_load_that_began_earlier_never_replaces_a_later_ones_value() {
        let cache = Arc::new(cache::<&'static str>());
        let (read_a, a_read) = mpsc::channel();
        let (go_on, resume) = mpsc::channel::<()>();
        let paused = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        || {
                            read_a.send(()).expect("the test listens");
                            resume.recv().expect("the test resumes it");
                            Ok("backup A")
                        },
                    )
                    .map(|value| *value)
            })
        };
        a_read.recv().expect("the shared load read A");
        // Its slot is free while it loads: a read now neither waits nor is
        // kept out.
        assert_eq!(
            read(&cache, Freshness::Now, || Ok("backup B")),
            Ok("backup B")
        );
        assert_eq!(
            read(&cache, Freshness::Shared, || Err("not loaded".to_string())),
            Ok("backup B"),
            "a shared read meanwhile takes the newer value"
        );
        go_on.send(()).expect("the load is waiting");
        assert_eq!(
            paused.join().expect("the shared load"),
            Ok("backup A"),
            "the paused read answers what it read"
        );
        assert_eq!(
            read(&cache, Freshness::Shared, || Err("not loaded".to_string())),
            Ok("backup B"),
            "the older load did not replace the newer value"
        );
    }

    /// A read that waited for a load that began before another load gave
    /// its value never answers the older value: it takes the later one
    /// kept, or reads now when that one was not kept (over the bound).
    #[test]
    fn a_read_that_waited_never_answers_a_value_older_than_one_given() {
        for (later, answered) in [(2, 2), (20, 3)] {
            // A value weighs itself; up to 10 is kept.
            let cache = Arc::new(TtlCache::new(TTL, 10, |value: &usize, _cap: usize| *value));
            let (read_a, a_read) = mpsc::channel();
            let (go_on, resume) = mpsc::channel::<()>();
            let paused = {
                let cache = Arc::clone(&cache);
                std::thread::spawn(move || {
                    cache
                        .get_at(
                            TARGET,
                            Freshness::Shared,
                            Instant::now,
                            || {},
                            || {
                                read_a.send(()).expect("the test listens");
                                resume.recv().expect("the test resumes it");
                                Ok(1)
                            },
                        )
                        .map(|value| *value)
                })
            };
            a_read.recv().expect("the shared load read its value");
            let (waiting, is_waiting) = mpsc::channel();
            let (answered_with, answer) = mpsc::channel();
            {
                let cache = Arc::clone(&cache);
                std::thread::spawn(move || {
                    let given = cache.get_at(
                        TARGET,
                        Freshness::Shared,
                        Instant::now,
                        move || waiting.send(()).expect("the test listens"),
                        || Ok(3),
                    );
                    answered_with
                        .send(given.map(|value| *value))
                        .expect("the test listens");
                });
            }
            is_waiting
                .recv()
                .expect("the second read waits for the load");
            assert_eq!(read(&cache, Freshness::Now, || Ok(later)), Ok(later));
            go_on.send(()).expect("the load is waiting");
            assert_eq!(paused.join().expect("the shared load"), Ok(1));
            assert_eq!(
                answer
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the waiter is answered"),
                Ok(answered),
                "after a later read gave {later}"
            );
            assert_eq!(
                read(&cache, Freshness::Shared, || Err("not loaded".to_string())),
                Ok(answered),
                "and the shared reads after it take that"
            );
        }
    }

    /// While a shared load reads the store, its slot's lock is free: a
    /// read of the kept value of another target, a read now and the
    /// sweep of the slots all go on at once.
    #[test]
    fn no_lock_is_held_while_a_shared_load_reads_the_store() {
        let cache = Arc::new(cache::<u32>());
        assert_eq!(
            cache
                .get_at(1, Freshness::Shared, Instant::now, || {}, || Ok(1))
                .map(|value| *value),
            Ok(1)
        );
        let (reading, started) = mpsc::channel();
        let (go_on, resume) = mpsc::channel::<()>();
        let slow = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                cache
                    .get_at(
                        2,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        || {
                            reading.send(()).expect("the test listens");
                            resume.recv().expect("the test resumes it");
                            Ok(2)
                        },
                    )
                    .map(|value| *value)
            })
        };
        started.recv().expect("the load began");
        assert!(
            cache.state.try_lock().is_ok(),
            "the lock is free while the load reads the store"
        );
        let (done, finished) = mpsc::channel();
        {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                let kept = cache.get_at(
                    1,
                    Freshness::Shared,
                    Instant::now,
                    || {},
                    || Err("not loaded".to_string()),
                );
                let now = cache.get_at(2, Freshness::Now, Instant::now, || {}, || Ok(3));
                done.send((kept.map(|value| *value), now.map(|value| *value)))
                    .expect("the test listens");
            });
        }
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(5)),
            Ok((Ok(1), Ok(3))),
            "neither read waited for the load in flight"
        );
        go_on.send(()).expect("the load is waiting");
        assert_eq!(slow.join().expect("the slow load"), Ok(2));
    }

    #[test]
    fn concurrent_shared_misses_load_once() {
        let cache = Arc::new(cache::<u32>());
        let loads = Arc::new(AtomicUsize::new(0));
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (cache, loads, barrier) =
                    (Arc::clone(&cache), Arc::clone(&loads), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    cache
                        .get_at(
                            TARGET,
                            Freshness::Shared,
                            Instant::now,
                            || {},
                            || {
                                loads.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(50));
                                Ok(42_u32)
                            },
                        )
                        .map(|value| *value)
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().expect("a reader thread"), Ok(42));
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    /// A read that waits for another's load first gives back what its
    /// request holds (`give_back_reader`): the load it waits for may need
    /// that very connection. The load here ends only once the waiter has
    /// given back; a read that finds its value, or loads, gives back
    /// nothing.
    #[test]
    fn a_read_that_waits_gives_back_its_reader_first_and_takes_the_loads_outcome() {
        let cache = Arc::new(cache::<u32>());
        let (given_back, waiter_gave_back) = mpsc::channel();
        let (reading, started) = mpsc::channel();
        let leader = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                cache.get_at(
                    TARGET,
                    Freshness::Shared,
                    Instant::now,
                    || panic!("the leader waits for no one"),
                    || {
                        reading.send(()).expect("the test listens");
                        waiter_gave_back
                            .recv_timeout(Duration::from_secs(10))
                            .map_err(|_| "the waiter kept its reader".to_string())?;
                        Err("down".to_string())
                    },
                )
            })
        };
        started.recv().expect("the load began");
        let waited = cache.get_at(
            TARGET,
            Freshness::Shared,
            Instant::now,
            move || given_back.send(()).expect("the load listens"),
            || panic!("a waiter does not load"),
        );
        assert_eq!(waited, Err("down".to_string()), "the flight's outcome");
        assert_eq!(leader.join().expect("the leader"), Err("down".to_string()));
        // Nothing kept: the next shared read loads, and gives back nothing.
        assert_eq!(
            cache
                .get_at(
                    TARGET,
                    Freshness::Shared,
                    Instant::now,
                    || panic!("no load in flight"),
                    || Ok(5)
                )
                .map(|value| *value),
            Ok(5)
        );
    }

    #[test]
    fn a_load_that_panics_fails_its_waiters_and_the_next_read_loads() {
        let cache = Arc::new(cache::<u32>());
        let (reading, started) = mpsc::channel();
        let (go_on, resume) = mpsc::channel::<()>();
        let panicking = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                cache.get_at(
                    TARGET,
                    Freshness::Shared,
                    Instant::now,
                    || {},
                    || {
                        reading.send(()).expect("the test listens");
                        resume.recv().expect("the test resumes it");
                        panic!("a load that panics")
                    },
                )
            })
        };
        started.recv().expect("the load began");
        let (waiting, is_waiting) = mpsc::channel();
        let (answered, answer) = mpsc::channel();
        let waiter = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                let given = cache.get_at(
                    TARGET,
                    Freshness::Shared,
                    Instant::now,
                    move || waiting.send(()).expect("the test listens"),
                    || Ok(0),
                );
                answered
                    .send(given.map(|value| *value))
                    .expect("the test listens");
            })
        };
        is_waiting
            .recv()
            .expect("the second read waits for the load");
        go_on.send(()).expect("the load is waiting");
        assert!(panicking.join().is_err(), "the load panicked");
        assert_eq!(
            answer
                .recv_timeout(Duration::from_secs(10))
                .expect("the waiter is answered"),
            Err(super::PANICKED.to_string())
        );
        waiter.join().expect("the waiter");
        assert_eq!(read(&cache, Freshness::Shared, || Ok(9)), Ok(9));
    }

    /// The review's size bound (PR #313 round 3): a value over the bound is
    /// returned whole and never kept, and the older value it would have
    /// replaced goes too; an expired value goes when a read sees it.
    #[test]
    fn a_value_over_the_bound_is_returned_but_not_kept_and_an_expired_one_goes() {
        let cache = TtlCache::new(TTL, 3, |text: &String, _cap: usize| text.len());
        let clock = Clock::new();
        let at = |freshness, load: &dyn Fn() -> Result<String, String>| {
            cache
                .get_at(TARGET, freshness, || clock.now(), || {}, load)
                .map(|value| (*value).clone())
        };
        assert_eq!(
            at(Freshness::Shared, &|| Ok("abc".into())),
            Ok("abc".into())
        );
        assert_eq!(
            at(Freshness::Now, &|| Ok("abcdef".into())),
            Ok("abcdef".into()),
            "the read that loaded it gets it whole"
        );
        assert_eq!(
            at(Freshness::Shared, &|| Ok("xyz".into())),
            Ok("xyz".into()),
            "neither the large value nor the older one was kept"
        );
        assert!(cache.lock().slots[0].kept.is_some());
        clock.advance(TTL);
        assert_eq!(
            at(Freshness::Now, &|| Err("down".into())),
            Err("down".into())
        );
        assert!(
            cache.lock().slots[0].kept.is_none(),
            "an expired value is dropped once seen, not held until replaced"
        );
    }

    #[test]
    fn each_target_keeps_its_own_value_and_idle_targets_are_swept() {
        let cache = cache::<u64>();
        for target in 0..20 {
            assert_eq!(
                cache
                    .get_at(
                        target,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        || Ok(target)
                    )
                    .map(|value| *value),
                Ok(target)
            );
        }
        for target in 12..20 {
            assert_eq!(
                cache
                    .get_at(
                        target,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        || { Err("not loaded".to_string()) }
                    )
                    .map(|value| *value),
                Ok(target),
                "target {target} reads its own value"
            );
        }
        let clock = Instant::now() + TTL;
        for target in 100..110 {
            let _ = cache.get_at(target, Freshness::Now, || clock, || {}, || Ok(target));
        }
        assert_eq!(
            cache.lock().slots.len(),
            10,
            "the expired targets' slots went; the ten in use stay"
        );
    }

    #[test]
    fn a_json_value_weighs_its_text_and_its_nodes() {
        assert_eq!(json_bytes(&json!(null)), 32);
        assert_eq!(json_bytes(&json!("abcd")), 36);
        assert_eq!(json_bytes(&json!([1, 2])), 96);
        assert_eq!(json_bytes(&json!({"ab": 1})), 98);
        let big = json!({"rows": vec!["x".repeat(1024); 1024]});
        assert!(
            json_bytes(&big) > KEPT_BYTES_MAX,
            "a 1 MiB board is not kept"
        );
    }

    #[test]
    fn json_bytes_capped_matches_the_walk_until_the_cap_and_rejects_past_it() {
        let small = json!({"ab": 1});
        assert_eq!(
            json_bytes_capped(&small, KEPT_BYTES_MAX),
            json_bytes(&small),
            "under the cap the capped walk returns the exact estimate"
        );
        // A four-byte string weighs 32 + 4 = 36; the cap is inclusive.
        assert_eq!(json_bytes_capped(&json!("abcd"), 36), 36);
        assert_eq!(
            json_bytes_capped(&json!("abcde"), 36),
            37,
            "one byte over the cap reports cap + 1"
        );
        let big = json!({"rows": vec!["x".repeat(1024); 1024]});
        assert_eq!(
            json_bytes_capped(&big, KEPT_BYTES_MAX),
            KEPT_BYTES_MAX + 1,
            "a large board short-circuits to the over-cap sentinel"
        );
        let huge_string = json!("y".repeat(10 << 20));
        assert_eq!(
            json_bytes_capped(&huge_string, KEPT_BYTES_MAX),
            KEPT_BYTES_MAX + 1,
            "a single huge string is rejected in O(1)"
        );
    }

    // The blocking spy weigh proves the size walk is not run under the
    // state mutex (Fix 4): while the spy is inside the weigh call the test
    // thread must still be able to take `state`'s lock.
    static SPY_WEIGH_ENTERED: AtomicBool = AtomicBool::new(false);
    static SPY_WEIGH_RELEASE: AtomicBool = AtomicBool::new(false);
    static SPY_WEIGH_CALLS: AtomicUsize = AtomicUsize::new(0);

    // The `&u32` is mandated by `TtlCache`'s `weigh: fn(&T, usize) -> usize`
    // contract, so the trivially-copy pass-by-ref suggestion does not apply.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn blocking_spy_weigh(value: &u32, _cap: usize) -> usize {
        SPY_WEIGH_CALLS.fetch_add(1, Ordering::SeqCst);
        SPY_WEIGH_ENTERED.store(true, Ordering::SeqCst);
        while !SPY_WEIGH_RELEASE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        *value as usize
    }

    #[test]
    fn the_size_walk_runs_before_the_state_lock_is_taken() {
        SPY_WEIGH_ENTERED.store(false, Ordering::SeqCst);
        SPY_WEIGH_RELEASE.store(false, Ordering::SeqCst);
        SPY_WEIGH_CALLS.store(0, Ordering::SeqCst);
        let cache = Arc::new(TtlCache::new(TTL, 100, blocking_spy_weigh));
        let (done_tx, done_rx) = mpsc::channel::<Result<u32, String>>();
        let worker = std::thread::spawn({
            let cache = Arc::clone(&cache);
            move || {
                let result = cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        || Ok(42_u32),
                    )
                    .map(|value| *value);
                let _ = done_tx.send(result);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !SPY_WEIGH_ENTERED.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the spy weigh was reached");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            cache.state.try_lock().is_ok(),
            "the size walk runs without the state mutex held"
        );
        SPY_WEIGH_RELEASE.store(true, Ordering::SeqCst);
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the worker finished"),
            Ok(42)
        );
        worker.join().expect("the weighing worker joined");
        assert_eq!(SPY_WEIGH_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn sweep_retains_a_slot_whose_waiter_has_not_resumed() {
        let cache = cache::<u32>();
        let mut state = cache.lock();
        for target in 0..(TARGETS_KEPT + 1) as u64 {
            state.slot(target);
        }
        assert!(state.slot(TARGET).idle(), "a fresh slot is idle");
        state.slot(TARGET).waiters = 1;
        assert!(
            !state.slot(TARGET).idle(),
            "a parked waiter makes the slot busy"
        );
        // A ninth, new target triggers the sweep path (len >= TARGETS_KEPT
        // and the requested target is absent).
        cache.sweep(&mut state, 200, Instant::now());
        assert_eq!(
            state.slots.len(),
            1,
            "every idle slot is swept; the waiter's slot is retained"
        );
        assert_eq!(state.slots[0].target, TARGET);
        assert_eq!(state.slots[0].waiters, 1);
        state.slot(TARGET).waiters = 0;
        assert!(
            state.slot(TARGET).idle(),
            "the last waiter leaving makes the slot idle again"
        );
    }

    /// A clock several threads can move together: nanos past a fixed start.
    struct SharedClock {
        start: Instant,
        offset_nanos: AtomicU64,
    }

    impl SharedClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                offset_nanos: AtomicU64::new(0),
            })
        }

        fn now(&self) -> Instant {
            self.start + Duration::from_nanos(self.offset_nanos.load(Ordering::SeqCst))
        }

        fn advance(&self, by: Duration) {
            let nanos = u64::try_from(by.as_nanos()).expect("test clock offset stays within u64");
            self.offset_nanos.fetch_add(nanos, Ordering::SeqCst);
        }
    }

    /// Poll until `TARGET` reports `wanted` waiters (the count is taken in
    /// the same lock as the flight handout).
    fn wait_for_waiters(cache: &TtlCache<u32>, wanted: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let count = cache
                .lock()
                .slots
                .iter()
                .find(|slot| slot.target == TARGET)
                .map_or(0, |slot| slot.waiters);
            if count == wanted {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {wanted} waiters (saw {count})"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Two delayed waiters on leader A; a later read now gives B, which is
    /// past its TTL by the time the waiters resume. Handoff rechecks the
    /// clock, drops B, and both waiters coalesce onto ONE fallback load.
    #[test]
    fn delayed_waiters_recheck_ttl_and_coalesce_the_fallback_load() {
        let ttl = Duration::from_secs(5);
        let cache = Arc::new(TtlCache::new(ttl, 100, |value: &u32, _cap: usize| {
            *value as usize
        }));
        let clock = SharedClock::new();

        let (a_read_tx, a_read_rx) = mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = mpsc::channel::<()>();
        let leader = std::thread::spawn({
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            move || {
                cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        move || clock.now(),
                        || {},
                        move || {
                            a_read_tx.send(()).expect("leader signals it is reading");
                            resume_a_rx.recv().expect("test resumes leader A");
                            Ok(1_u32)
                        },
                    )
                    .map(|value| *value)
            }
        });
        a_read_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("leader A started its load");

        let fallback_loads = Arc::new(AtomicUsize::new(0));
        let spawn_waiter = || {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let fallback_loads = Arc::clone(&fallback_loads);
            let (result_tx, result_rx) = mpsc::channel::<Result<u32, String>>();
            std::thread::spawn(move || {
                let result = cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        move || clock.now(),
                        || {},
                        move || {
                            fallback_loads.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(20));
                            Ok(77_u32)
                        },
                    )
                    .map(|value| *value);
                let _ = result_tx.send(result);
            });
            result_rx
        };
        let rx1 = spawn_waiter();
        let rx2 = spawn_waiter();
        wait_for_waiters(&cache, 2);

        // A later read now gives B=20 at clock offset zero; it is kept.
        assert_eq!(
            cache
                .get_at(TARGET, Freshness::Now, || clock.now(), || {}, || Ok(20_u32))
                .map(|value| *value),
            Ok(20)
        );
        // The clock passes B's (and A's) TTL before the parked waiters resume.
        clock.advance(ttl + Duration::from_millis(1));
        resume_a_tx.send(()).expect("release leader A");
        assert_eq!(leader.join().expect("leader A joined"), Ok(1));

        assert_eq!(
            rx1.recv_timeout(Duration::from_secs(10))
                .expect("waiter 1 answered"),
            Ok(77),
            "the expired newer B is not handed out"
        );
        assert_eq!(
            rx2.recv_timeout(Duration::from_secs(10))
                .expect("waiter 2 answered"),
            Ok(77)
        );
        assert_eq!(
            fallback_loads.load(Ordering::SeqCst),
            1,
            "the delayed waiters coalesce onto one fallback load"
        );
        // The coalesced fallback value is kept at the advanced clock.
        assert_eq!(
            cache
                .get_at(
                    TARGET,
                    Freshness::Shared,
                    || clock.now(),
                    || {},
                    || Err("the kept 77 should serve".to_string())
                )
                .map(|value| *value),
            Ok(77)
        );
    }

    /// The same coalescing when the newer B is over the size bound (never
    /// kept): two waiters both get the single fallback load's value.
    #[test]
    fn delayed_waiters_coalesce_fallback_after_an_oversized_newer_value() {
        let cache = Arc::new(TtlCache::new(TTL, 10, |value: &u32, _cap: usize| {
            *value as usize
        }));

        let (a_read_tx, a_read_rx) = mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = mpsc::channel::<()>();
        let leader = std::thread::spawn({
            let cache = Arc::clone(&cache);
            move || {
                cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        move || {
                            a_read_tx.send(()).expect("leader signals");
                            resume_a_rx.recv().expect("test resumes leader");
                            Ok(1_u32)
                        },
                    )
                    .map(|value| *value)
            }
        });
        a_read_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("leader A started");

        let fallback_loads = Arc::new(AtomicUsize::new(0));
        let spawn_waiter = || {
            let cache = Arc::clone(&cache);
            let fallback_loads = Arc::clone(&fallback_loads);
            let (result_tx, result_rx) = mpsc::channel::<Result<u32, String>>();
            std::thread::spawn(move || {
                let result = cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        Instant::now,
                        || {},
                        move || {
                            fallback_loads.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(20));
                            Ok(77_u32)
                        },
                    )
                    .map(|value| *value);
                let _ = result_tx.send(result);
            });
            result_rx
        };
        let rx1 = spawn_waiter();
        let rx2 = spawn_waiter();
        wait_for_waiters(&cache, 2);

        // B=20 weighs 20 against a cap of 10: returned to this read, never kept.
        assert_eq!(read(&cache, Freshness::Now, || Ok(20_u32)), Ok(20));
        resume_a_tx.send(()).expect("release leader A");
        assert_eq!(leader.join().expect("leader joined"), Ok(1));

        assert_eq!(
            rx1.recv_timeout(Duration::from_secs(10)).expect("waiter 1"),
            Ok(77)
        );
        assert_eq!(
            rx2.recv_timeout(Duration::from_secs(10)).expect("waiter 2"),
            Ok(77)
        );
        assert_eq!(
            fallback_loads.load(Ordering::SeqCst),
            1,
            "one coalesced fallback load serves both waiters"
        );
    }

    /// A single waiter that resumes only after the waited flight's own
    /// value aged past the TTL falls back instead of receiving stale A.
    #[test]
    fn a_waiter_resuming_after_the_ttl_falls_back_to_a_fresh_load() {
        let ttl = Duration::from_secs(5);
        let cache = Arc::new(TtlCache::new(ttl, 100, |value: &u32, _cap: usize| {
            *value as usize
        }));
        let clock = SharedClock::new();

        let (a_read_tx, a_read_rx) = mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = mpsc::channel::<()>();
        let leader = std::thread::spawn({
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            move || {
                cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        move || clock.now(),
                        || {},
                        move || {
                            a_read_tx.send(()).expect("leader signals");
                            resume_a_rx.recv().expect("test resumes");
                            Ok(1_u32)
                        },
                    )
                    .map(|value| *value)
            }
        });
        a_read_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("leader started");

        let fallback_loads = Arc::new(AtomicUsize::new(0));
        let (result_tx, result_rx) = mpsc::channel::<Result<u32, String>>();
        let waiter = std::thread::spawn({
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let fallback_loads = Arc::clone(&fallback_loads);
            move || {
                let result = cache
                    .get_at(
                        TARGET,
                        Freshness::Shared,
                        move || clock.now(),
                        || {},
                        move || {
                            fallback_loads.fetch_add(1, Ordering::SeqCst);
                            Ok(55_u32)
                        },
                    )
                    .map(|value| *value);
                let _ = result_tx.send(result);
            }
        });
        wait_for_waiters(&cache, 1);
        clock.advance(ttl + Duration::from_millis(1));
        resume_a_tx.send(()).expect("release leader");
        assert_eq!(leader.join().expect("leader joined"), Ok(1));
        assert_eq!(
            result_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("waiter answered"),
            Ok(55),
            "the aged flight value is not returned as a shared answer"
        );
        waiter.join().expect("waiter joined");
        assert_eq!(fallback_loads.load(Ordering::SeqCst), 1);
    }
}
