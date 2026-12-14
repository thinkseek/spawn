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
