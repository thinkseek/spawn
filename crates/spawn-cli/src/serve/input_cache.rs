//! TTL cache for slow shared board inputs (`host_disk`, backups, label facts) with generation ordering and singleflight coalescing.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::lock::lock;

pub(super) const KEPT_BYTES_MAX: usize = 1 << 20;
const TARGETS_KEPT: usize = 8;
const PANICKED: &str = "the load of a shared input panicked";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Freshness {
    Now,
    Shared,
}

impl Freshness {
    pub(super) const fn of(accepted: Duration) -> Self {
        if accepted.is_zero() {
            Self::Now
        } else {
            Self::Shared
        }
    }
}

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
                .map(|(k, v)| NODE + k.len() + json_bytes(v))
                .sum::<usize>()
        }
    }
}

pub(super) fn json_bytes_capped(value: &Value, cap: usize) -> usize {
    let mut total = 0usize;
    if add_json_bytes(value, &mut total, cap) {
        total
    } else {
        cap.saturating_add(1)
    }
}

fn add_json_bytes(value: &Value, total: &mut usize, cap: usize) -> bool {
    const NODE: usize = 32;
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => add_bytes(total, NODE, cap),
        Value::String(text) => add_bytes(total, NODE.saturating_add(text.len()), cap),
        Value::Array(items) => {
            add_bytes(total, NODE, cap) && items.iter().all(|i| add_json_bytes(i, total, cap))
        }
        Value::Object(fields) => {
            add_bytes(total, NODE, cap)
                && fields.iter().all(|(k, child)| {
                    add_bytes(total, NODE.saturating_add(k.len()), cap)
                        && add_json_bytes(child, total, cap)
                })
        }
    }
}

fn add_bytes(total: &mut usize, cost: usize, cap: usize) -> bool {
    *total = total.saturating_add(cost);
    *total <= cap
}

struct Kept<T> {
    at: Instant,
    value: Arc<T>,
}

pub(super) struct Flight<T> {
    pub(super) generation: u64,
    pub(super) at: Instant,
    outcome: Mutex<Option<Result<Arc<T>, String>>>,
    ended: Condvar,
}

impl<T> Flight<T> {
    pub(super) fn new(generation: u64, at: Instant) -> Arc<Self> {
        Arc::new(Self {
            generation,
            at,
            outcome: Mutex::new(None),
            ended: Condvar::new(),
        })
    }

    pub(super) fn wait(&self) -> Result<Arc<T>, String> {
        let mut outcome = lock(&self.outcome);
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

    pub(super) fn end(&self, given: Result<Arc<T>, String>) {
        *lock(&self.outcome) = Some(given);
        self.ended.notify_all();
    }
}

struct Slot<T> {
    target: u64,
    kept: Option<Kept<T>>,
    flight: Option<Arc<Flight<T>>>,
    newest: u64,
    loading: usize,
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
    next: u64,
    slots: Vec<Slot<T>>,
}

impl<T> State<T> {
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

    fn begin(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
}

pub(super) struct TtlCache<T> {
    state: Mutex<State<T>>,
    ttl: Duration,
    max_bytes: usize,
    weigh: fn(&T, usize) -> usize,
}

enum Role<T> {
    Take(Arc<T>),
    Wait(Arc<Flight<T>>),
    Load(u64, Instant, Option<Arc<Flight<T>>>),
}

enum WaitDecision<T> {
    Take(Arc<T>),
    Settle(Result<Arc<T>, String>),
    Fallback,
}

struct WaiterHold<'a, T> {
    cache: &'a TtlCache<T>,
    target: u64,
}

impl<T> Drop for WaiterHold<'_, T> {
    fn drop(&mut self) {
        let mut state = lock(&self.cache.state);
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

    pub(super) fn get(
        &self,
        freshness: Freshness,
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        self.get_for_target(super::reader_target(), freshness, load)
    }

    pub(super) fn get_for_target(
        &self,
        target: u64,
        freshness: Freshness,
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        self.get_at(
            target,
            freshness,
            Instant::now,
            super::give_back_reader,
            load,
        )
    }

    pub(super) fn invalidate_all(&self) {
        let mut state = lock(&self.state);
        let generation = state.begin();
        for slot in &mut state.slots {
            slot.newest = generation;
            slot.kept = None;
            slot.flight = None;
        }
    }

    fn get_at(
        &self,
        target: u64,
        freshness: Freshness,
        now: impl Fn() -> Instant,
        before_wait: impl FnOnce(),
        load: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        match freshness {
            Freshness::Now => {
                let (generation, at) = {
                    let mut state = lock(&self.state);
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
                let mut state = lock(&self.state);
                let at = now();
                self.sweep(&mut state, target, at);
                self.drop_expired(state.slot(target), at);
                let has_kept = state.slot(target).kept.is_some();
                let flight = state.slot(target).flight.clone();
                if has_kept {
                    Role::Take(Arc::clone(
                        &state.slot(target).kept.as_ref().expect("has_kept").value,
                    ))
                } else if let Some(flight) = flight {
                    state.slot(target).waiters += 1;
                    Role::Wait(flight)
                } else {
                    let generation = state.begin();
                    let flight = Flight::new(generation, at);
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
                        WaitDecision::Fallback => {}
                    }
                }
            }
        }
    }

    fn handoff(
        &self,
        target: u64,
        at: Instant,
        flight: &Flight<T>,
        given: Result<Arc<T>, String>,
    ) -> WaitDecision<T> {
        let mut state = lock(&self.state);
        let slot = state.slot(target);
        self.drop_expired(slot, at);
        if slot.newest > flight.generation {
            return slot.kept.as_ref().map_or(WaitDecision::Fallback, |k| {
                WaitDecision::Take(Arc::clone(&k.value))
            });
        }
        if given.is_ok() && at.saturating_duration_since(flight.at) >= self.ttl {
            return WaitDecision::Fallback;
        }
        WaitDecision::Settle(given)
    }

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

    fn sweep(&self, state: &mut State<T>, target: u64, at: Instant) {
        if state.slots.len() < TARGETS_KEPT || state.slots.iter().any(|s| s.target == target) {
            return;
        }
        for slot in &mut state.slots {
            self.drop_expired(slot, at);
        }
        state.slots.retain(|s| !s.idle());
    }

    fn drop_expired(&self, slot: &mut Slot<T>, at: Instant) {
        if slot
            .kept
            .as_ref()
            .is_some_and(|k| at.saturating_duration_since(k.at) >= self.ttl)
        {
            slot.kept = None;
        }
    }
}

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
        let weight = given
            .as_ref()
            .ok()
            .map(|value| (self.cache.weigh)(value.as_ref(), self.cache.max_bytes));
        {
            let mut state = lock(&self.cache.state);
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

    #[test]
    fn ttl_cache_expiry_and_invalidate_all() {
        let cache = TtlCache::new(TTL, 64, |v: &usize, _| *v);
        let loads = AtomicUsize::new(0);
        let start = Instant::now();
        let load = || Ok(loads.fetch_add(1, Ordering::SeqCst) + 1);
        assert_eq!(
            *cache
                .get_at(1, Freshness::Shared, || start, || {}, load)
                .unwrap(),
            1
        );
        assert_eq!(
            *cache
                .get_at(1, Freshness::Shared, || start + TTL, || {}, load)
                .unwrap(),
            2
        );
        cache.invalidate_all();
        assert_eq!(
            *cache
                .get_at(
                    1,
                    Freshness::Shared,
                    || start + TTL + Duration::from_secs(1),
                    || {},
                    load,
                )
                .unwrap(),
            3
        );
    }
}
