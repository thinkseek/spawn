//! The key cache: `node_id → (Ed25519 key, boot id)` of the nodes whose
//! signature the gateway verified against the ledger's key, for 120 s, at
//! most 4096 of them. A hit verifies a request with no database call at
//! all (a bad signature is refused at once); the verbs that never touch
//! the ledger (artifacts, the registry manifest, a result's upload) need
//! one (`409 beat_first` on a miss). `revoked` and `unknown_node` evict.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use spawn_node_proto::PublicKey;

/// How long an entry is believed.
pub const KEY_TTL: Duration = Duration::from_mins(2);
/// The most entries held.
pub const MAX_KEYS: usize = 4096;

/// A node's verified key and the boot it was last verified for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedKey {
    /// Verified Ed25519 public key for the node.
    pub key: PublicKey,
    /// Boot identifier associated with the verified key.
    pub boot_id: String,
    /// Canonical node name learned from `spawn_node_gw_beat`, if available.
    pub node_name: Option<String>,
}

#[derive(Debug)]
struct Entry {
    cached: CachedKey,
    at: Instant,
}

/// The cache; shared by every worker.
#[derive(Debug)]
pub struct KeyCache {
    entries: Mutex<HashMap<String, Entry>>,
    ttl: Duration,
    cap: usize,
}

impl Default for KeyCache {
    fn default() -> Self {
        Self::new(KEY_TTL, MAX_KEYS)
    }
}

impl KeyCache {
    /// Creates an empty key cache with entry lifetime `ttl` and maximum capacity `cap`.
    pub fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            cap: cap.max(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The live entry of `node_id`; an expired one is dropped.
    pub fn get(&self, node_id: &str) -> Option<CachedKey> {
        let mut entries = self.lock();
        match entries.get(node_id) {
            Some(entry) if entry.at.elapsed() < self.ttl => Some(entry.cached.clone()),
            Some(_) => {
                entries.remove(node_id);
                None
            }
            None => None,
        }
    }

    /// Checks under the cache lock that `node_id` holds an unexpired entry
    /// matching `boot_id`, and executes `op` while holding the lock.
    pub fn while_authorized(&self, node_id: &str, boot_id: &str, op: impl FnOnce()) -> bool {
        let mut entries = self.lock();
        match entries.get(node_id) {
            Some(entry) if entry.at.elapsed() < self.ttl && entry.cached.boot_id == boot_id => {
                op();
                true
            }
            Some(entry) if entry.at.elapsed() >= self.ttl => {
                entries.remove(node_id);
                false
            }
            _ => false,
        }
    }

    /// Remember a key verified now; when full, expired entries go first,
    /// then the oldest.
    pub fn insert(&self, node_id: &str, key: PublicKey, boot_id: &str) {
        let _ = self.insert_with_name(node_id, key, boot_id, None);
    }

    /// Remember a key verified now together with its canonical ledger `name`,
    /// evicting any previous `node_id` cached for the same canonical `name`.
    pub fn insert_with_name(
        &self,
        node_id: &str,
        key: PublicKey,
        boot_id: &str,
        node_name: Option<String>,
    ) -> Vec<String> {
        let mut entries = self.lock();
        let preserved_name = node_name.or_else(|| {
            entries
                .get(node_id)
                .filter(|entry| entry.cached.boot_id == boot_id)
                .and_then(|entry| entry.cached.node_name.clone())
        });
        let evicted_ids = preserved_name
            .as_deref()
            .map(|canonical_name| evict_name_entries(&mut entries, canonical_name, node_id))
            .unwrap_or_default();
        if !entries.contains_key(node_id) && entries.len() >= self.cap {
            let ttl = self.ttl;
            entries.retain(|_, entry| entry.at.elapsed() < ttl);
            if entries.len() >= self.cap {
                let oldest = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.at)
                    .map(|(id, _)| id.clone());
                if let Some(oldest) = oldest {
                    entries.remove(&oldest);
                }
            }
        }
        entries.insert(
            node_id.to_string(),
            Entry {
                cached: CachedKey {
                    key,
                    boot_id: boot_id.to_string(),
                    node_name: preserved_name,
                },
                at: Instant::now(),
            },
        );
        evicted_ids
    }

    /// Refreshes `key` and the cache entry's timestamp only if `node_id` is
    /// already present, unexpired, and matches `boot_id`, preserving `node_name`.
    pub fn refresh_if_present(&self, node_id: &str, key: PublicKey, boot_id: &str) -> bool {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(node_id) else {
            return false;
        };
        if entry.at.elapsed() >= self.ttl {
            entries.remove(node_id);
            return false;
        }
        if entry.cached.boot_id != boot_id {
            return false;
        }
        entry.cached.key = key;
        entry.at = Instant::now();
        true
    }

    /// Removes any cached public key for `node_id`.
    pub fn evict(&self, node_id: &str) {
        self.lock().remove(node_id);
    }

    /// Removes `node_id` (if present) and every cached public key bound to
    /// `node_name`, returning all evicted `node_id`s without inserting anything.
    pub fn evict_by_id_or_name(&self, node_id: &str, node_name: Option<&str>) -> Vec<String> {
        let mut entries = self.lock();
        let mut evicted_ids = Vec::new();
        entries.retain(|id, entry| {
            let matches_id = id == node_id;
            let matches_name =
                node_name.is_some_and(|name| entry.cached.node_name.as_deref() == Some(name));
            if matches_id || matches_name {
                evicted_ids.push(id.clone());
                false
            } else {
                true
            }
        });
        evicted_ids
    }

    /// Returns the number of entries currently in the cache (including unexpired and uncollected ones).
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Returns `true` when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn evict_name_entries(
    entries: &mut HashMap<String, Entry>,
    node_name: &str,
    keep_node_id: &str,
) -> Vec<String> {
    let mut evicted_ids = Vec::new();
    entries.retain(|other_id, entry| {
        if other_id != keep_node_id && entry.cached.node_name.as_deref() == Some(node_name) {
            evicted_ids.push(other_id.clone());
            false
        } else {
            true
        }
    });
    evicted_ids
}
