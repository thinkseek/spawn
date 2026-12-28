//! Token-bucket rate limiter per source IP and per `node_id` with atomic SIGHUP rate reloads.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Rate-limit refill window (10 s).
pub const WINDOW: Duration = Duration::from_secs(10);
/// Default API requests per window.
pub const API_PER_WINDOW: u32 = 200;
/// Default artifact/CAS requests per window.
pub const ARTIFACT_PER_WINDOW: u32 = 2_000;
const PRUNE_AT: usize = 16 * 1024;
const MAX_BUCKETS: usize = 64 * 1024;

/// Rate-limit traffic class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// Control-plane and ledger-backed JSON API requests.
    Api,
    /// Artifact, CAS batch, and manifest requests.
    Artifact,
}

/// Per-[`WINDOW`] allowances for each traffic class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    /// API verb allowance per window.
    pub api: u32,
    /// Artifact/CAS allowance per window.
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
    fn pack(self) -> u64 {
        (u64::from(self.api) << 32) | u64::from(self.artifact)
    }

    fn unpack(packed: u64) -> Self {
        let word = |bits: u64| u32::try_from(bits & u64::from(u32::MAX)).unwrap_or(u32::MAX);
        Self {
            api: word(packed >> 32),
            artifact: word(packed),
        }
    }

    /// Allowance for `class`.
    pub fn of(self, class: Class) -> u32 {
        match class {
            Class::Api => self.api,
            Class::Artifact => self.artifact,
        }
    }
}

/// Paced subject key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Subject {
    /// Client source IP address.
    Source(IpAddr),
    /// Node identifier.
    Node(String),
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Shared thread-safe rate limiter.
#[derive(Debug)]
pub struct Limiter {
    buckets: Mutex<HashMap<(Class, Subject), Bucket>>,
    rates: AtomicU64,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new(Rates::default())
    }
}

impl Limiter {
    /// Builds a limiter configured at `rates`.
    pub fn new(rates: Rates) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            rates: AtomicU64::new(rates.pack()),
        }
    }

    /// Atomically updates active rate allowances.
    pub fn set_rates(&self, rates: Rates) {
        self.rates.store(rates.pack(), Ordering::Release);
    }

    /// Current active rate allowances.
    pub fn rates(&self) -> Rates {
        Rates::unpack(self.rates.load(Ordering::Acquire))
    }

    /// Consumes one token from `source`'s pre-auth bucket, or returns false.
    ///
    /// Runs before any signature verification, so it must never allocate or
    /// debit an attacker-chosen [`Subject::Node`] bucket.
    pub fn allow_source(&self, class: Class, source: IpAddr) -> bool {
        self.take_subject(class, Subject::Source(source))
    }

    /// Consumes one token from `node_id`'s post-auth bucket, or returns false.
    ///
    /// Callers must only invoke this after the request signature has been
    /// verified against the cached or ledger-pinned node key.
    pub fn allow_node(&self, class: Class, node_id: &str) -> bool {
        self.take_subject(class, Subject::Node(node_id.to_string()))
    }

    fn take_subject(&self, class: Class, subject: Subject) -> bool {
        let (rates, now) = (self.rates(), Instant::now());
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if buckets.len() >= PRUNE_AT {
            buckets.retain(|(c, _), b| {
                let cap = rates.of(*c);
                refill(cap, *b, now) < f64::from(cap)
            });
        }
        let cap = rates.of(class);
        take(&mut buckets, (class, subject), cap, now)
    }
}

fn refill(cap: u32, bucket: Bucket, now: Instant) -> f64 {
    let cap = f64::from(cap);
    (bucket.tokens + now.duration_since(bucket.at).as_secs_f64() * (cap / WINDOW.as_secs_f64()))
        .min(cap)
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
