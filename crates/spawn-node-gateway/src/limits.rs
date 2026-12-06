//! Pacing (section 2.6): token buckets per source address and per
//! `node_id`, 200 requests per 10 s for the API verbs and 2000 per 10 s for
//! artifacts, CAS batch endpoints and the registry manifest (a job fetches
//! several). Over it: `429 busy`, signed.
//!
//! The two allowances are [`crate::limits::Rates`]: set at start
//! (`SPAWN_NODE_GATEWAY_API_PER_WINDOW`,
//! `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW`) and swapped in place by a SIGHUP
//! reload ([`crate::limits::Limiter::set_rates`], [`crate::reload`]), both
//! in one store. Each request reads both at once as it is paced (never one
//! reload's API allowance with another's artifact one), and a bucket never
//! holds more than the allowance in force.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The bucket's window.
pub const WINDOW: Duration = Duration::from_secs(10);
/// Requests per window of the API verbs.
pub const API_PER_WINDOW: u32 = 200;
/// Requests per window of artifact, CAS batch and manifest GETs/PUTs.
pub const ARTIFACT_PER_WINDOW: u32 = 2_000;
/// Buckets held before the full (idle) ones are dropped.
const PRUNE_AT: usize = 16 * 1024;
/// Buckets held at most; a new subject past it is refused.
const MAX_BUCKETS: usize = 64 * 1024;

/// Which allowance a request draws on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// Control-plane and ledger-backed JSON API requests.
    Api,
    /// Artifact blob and registry manifest download requests.
    Artifact,
}

/// Requests per [`WINDOW`] of each class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    /// Of the API verbs.
    pub api: u32,
    /// Of artifact and manifest GETs.
    pub artifact: u32,
}

impl Default for Rates {
    fn default() -> Self {
        Self {
            api: API_PER_WINDOW,
            artifact: ARTIFACT_PER_WINDOW,
        }
    }
}

impl Rates {
    /// Both allowances as one word: `api` in the high 32 bits.
    fn pack(self) -> u64 {
        (u64::from(self.api) << 32) | u64::from(self.artifact)
    }

    /// The allowances [`Rates::pack`] packed.
    fn unpack(packed: u64) -> Self {
        let word = |bits: u64| u32::try_from(bits & u64::from(u32::MAX)).unwrap_or(u32::MAX);
        Self {
            api: word(packed >> 32),
            artifact: word(packed),
        }
    }

    /// The allowance `class` draws on.
    pub fn of(self, class: Class) -> u32 {
        match class {
            Class::Api => self.api,
            Class::Artifact => self.artifact,
        }
    }
}

/// Who a bucket paces.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Subject {
    /// Rate limit bucket keyed by client IP address.
    Source(IpAddr),
    /// Rate limit bucket keyed by node identifier.
    Node(String),
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Every bucket, and the allowances in force; shared by the workers.
#[derive(Debug)]
pub struct Limiter {
    buckets: Mutex<HashMap<(Class, Subject), Bucket>>,
    /// The allowances in force, one snapshot ([`Rates::pack`]).
    rates: AtomicU64,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new(Rates::default())
    }
}

impl Limiter {
    /// Buckets paced at `rates`.
    pub fn new(rates: Rates) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            rates: AtomicU64::new(rates.pack()),
        }
    }

    /// Swap the allowances in place (a reload), both in one store: the next
    /// request is paced at them, and a fuller bucket is cut to the new
    /// allowance as it is next read.
    pub fn set_rates(&self, rates: Rates) {
        self.rates.store(rates.pack(), Ordering::Release);
    }

    /// The allowances in force, both of one store.
    pub fn rates(&self) -> Rates {
        Rates::unpack(self.rates.load(Ordering::Acquire))
    }

    /// Takes one token from the source's bucket and one from the node's;
    /// false (and nothing taken from the second) when either is empty. The
    /// allowances are read once: the prune and both buckets use one
    /// snapshot.
    pub fn allow(&self, class: Class, source: IpAddr, node_id: &str) -> bool {
        let rates = self.rates();
        let now = Instant::now();
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if buckets.len() >= PRUNE_AT {
            buckets.retain(|(class, _), bucket| {
                let cap = rates.of(*class);
                refill(cap, *bucket, now) < f64::from(cap)
            });
        }
        let cap = rates.of(class);
        take(&mut buckets, (class, Subject::Source(source)), cap, now)
            && take(
                &mut buckets,
                (class, Subject::Node(node_id.to_string())),
                cap,
                now,
            )
    }
}

/// `bucket`'s tokens now, filled at `cap` per [`WINDOW`] and never past it.
fn refill(cap: u32, bucket: Bucket, now: Instant) -> f64 {
    let cap = f64::from(cap);
    let rate = cap / WINDOW.as_secs_f64();
    (bucket.tokens + now.duration_since(bucket.at).as_secs_f64() * rate).min(cap)
}

fn take(
    buckets: &mut HashMap<(Class, Subject), Bucket>,
    key: (Class, Subject),
    cap: u32,
    now: Instant,
) -> bool {
    let tokens = match buckets.get(&key) {
        Some(bucket) => refill(cap, *bucket, now),
        None if buckets.len() >= MAX_BUCKETS => return false,
        None => f64::from(cap),
    };
    if tokens < 1.0 {
        buckets.insert(key, Bucket { tokens, at: now });
        return false;
    }
    buckets.insert(
        key,
        Bucket {
            tokens: tokens - 1.0,
            at: now,
        },
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_allowances_are_the_track_2b_bumps() {
        // Track 2B (perf/network-100x): the API allowance rose 20 -> 200 and
        // the artifact/CAS-batch allowance 200 -> 2000 per 10 s window.
        assert_eq!(API_PER_WINDOW, 200);
        assert_eq!(ARTIFACT_PER_WINDOW, 2_000);
        assert_eq!(
            Rates::default(),
            Rates {
                api: API_PER_WINDOW,
                artifact: ARTIFACT_PER_WINDOW,
            }
        );
    }

    #[test]
    fn the_allowance_is_exactly_the_window_cap_then_the_next_waits() {
        // Small explicit caps keep the consumption loop far below the window
        // refill timescale, so the cap+1 verdict is deterministic (the default
        // 2000-token bucket refills fast enough that a 2000-iteration loop
        // itself can accrue a couple of tokens on a loaded host).
        let limiter = Limiter::new(Rates {
            api: 4,
            artifact: 6,
        });
        let source: IpAddr = "192.0.2.1".parse().unwrap();
        for _ in 0..4 {
            assert!(limiter.allow(Class::Api, source, "n1"));
        }
        assert!(!limiter.allow(Class::Api, source, "n1"));
        // Another node from the same source is paced by the source bucket.
        assert!(!limiter.allow(Class::Api, source, "n2"));
        // Artifacts draw on their own, larger allowance.
        for _ in 0..6 {
            assert!(limiter.allow(Class::Artifact, source, "n1"));
        }
        assert!(!limiter.allow(Class::Artifact, source, "n1"));
        // Another source and node is untouched.
        assert!(limiter.allow(Class::Api, "192.0.2.2".parse().unwrap(), "n3"));
    }

    #[test]
    fn a_reload_swaps_the_allowances_in_place() {
        let limiter = Limiter::new(Rates {
            api: 2,
            artifact: 3,
        });
        let first: IpAddr = "192.0.2.9".parse().unwrap();
        assert!(limiter.allow(Class::Api, first, "n1"));
        assert!(limiter.allow(Class::Api, first, "n1"));
        assert!(!limiter.allow(Class::Api, first, "n1"));
        // Raised: the next subject is paced at the new allowance.
        let raised = Rates {
            api: 5,
            artifact: 3,
        };
        limiter.set_rates(raised);
        assert_eq!(limiter.rates(), raised);
        let second: IpAddr = "192.0.2.10".parse().unwrap();
        for _ in 0..5 {
            assert!(limiter.allow(Class::Api, second, "n2"));
        }
        assert!(!limiter.allow(Class::Api, second, "n2"));
        // Lowered: a full bucket holds no more than the allowance in force.
        limiter.set_rates(Rates {
            api: 1,
            artifact: 3,
        });
        let third: IpAddr = "192.0.2.11".parse().unwrap();
        assert!(limiter.allow(Class::Api, third, "n3"));
        assert!(!limiter.allow(Class::Api, third, "n3"));
        assert_eq!(Rates::default().of(Class::Artifact), ARTIFACT_PER_WINDOW);
    }

    /// Both allowances travel as one word: every pair, the extremes
    /// included, comes back whole from one load.
    #[test]
    fn the_allowances_are_one_snapshot() {
        for rates in [
            Rates::default(),
            Rates {
                api: 1,
                artifact: MAX_TEST_RATE,
            },
            Rates {
                api: MAX_TEST_RATE,
                artifact: 1,
            },
            Rates {
                api: u32::MAX,
                artifact: u32::MAX,
            },
        ] {
            assert_eq!(Rates::unpack(rates.pack()), rates);
            let limiter = Limiter::new(Rates::default());
            limiter.set_rates(rates);
            assert_eq!(limiter.rates(), rates);
        }
    }

    const MAX_TEST_RATE: u32 = 1_000_000;
}
