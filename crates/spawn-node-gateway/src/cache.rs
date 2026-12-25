//! Bounded in-memory node Ed25519 key cache (`node_id -> (key, boot_id, node_name)`).

use std::collections::HashMap;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use spawn_node_proto::PublicKey;

/// Default entry TTL (2 minutes).
pub const KEY_TTL: Duration = Duration::from_mins(2);
/// Default maximum cached node entries.
pub const MAX_KEYS: usize = 4096;

/// Verified node public key, active boot ID, and optional canonical node name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedKey {
    /// Verified Ed25519 public key.
    pub key: PublicKey,
    /// Active boot identifier.
    pub boot_id: String,
    /// Canonical node name learned from `spawn_node_gw_beat`.
    pub node_name: Option<String>,
}

#[derive(Debug)]
struct Entry {
    cached: CachedKey,
    at: Instant,
}

/// Thread-safe TTL + capacity-bounded node key cache.
#[derive(Debug)]
pub struct KeyCache {
    entries: RwLock<HashMap<String, Entry>>,
    ttl: Duration,
    cap: usize,
}

impl Default for KeyCache {
    fn default() -> Self {
        Self::new(KEY_TTL, MAX_KEYS)
    }
}

impl KeyCache {
    /// Creates an empty key cache with entry lifetime `ttl` and capacity `cap`.
    pub fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            ttl,
            cap: cap.max(1),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, HashMap<String, Entry>> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, HashMap<String, Entry>> {
        self.entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn evict_if_expired(&self, node_id: &str) {
        let mut entries = self.write();
        if entries
            .get(node_id)
            .is_some_and(|e| e.at.elapsed() >= self.ttl)
        {
            entries.remove(node_id);
        }
    }

    /// Returns true iff `node_id` holds an unexpired entry matching `boot_id` without cloning.
    pub fn is_authorized(&self, node_id: &str, boot_id: &str) -> bool {
        let expired = {
            let entries = self.read();
            match entries.get(node_id) {
                Some(entry) if entry.at.elapsed() < self.ttl => {
                    return entry.cached.boot_id == boot_id;
                }
                Some(_) => true,
                None => false,
            }
        };
        if expired {
            self.evict_if_expired(node_id);
        }
        false
    }

    /// Returns the unexpired cached key for `node_id`, evicting expired entries.
    pub fn get(&self, node_id: &str) -> Option<CachedKey> {
        let expired = {
            let entries = self.read();
            match entries.get(node_id) {
                Some(entry) if entry.at.elapsed() < self.ttl => {
                    return Some(entry.cached.clone());
                }
                Some(_) => true,
                None => false,
            }
        };
        if expired {
            self.evict_if_expired(node_id);
        }
        None
    }

    /// Returns `true` iff an unexpired entry records the canonical `node_name`.
    ///
    /// Used by the terminal bridge to distinguish a node the gateway has
    /// admitted (recent authenticated heartbeat) from a name it has never
    /// seen, so callers get a client error instead of a 503 for unknown names.
    pub fn has_node_name(&self, node_name: &str) -> bool {
        self.read().values().any(|entry| {
            entry.at.elapsed() < self.ttl && entry.cached.node_name.as_deref() == Some(node_name)
        })
    }

    /// Runs `op` under a shared read lock iff `node_id` holds an unexpired entry matching `boot_id`.
    pub fn while_authorized(&self, node_id: &str, boot_id: &str, op: impl FnOnce()) -> bool {
        let expired = {
            let entries = self.read();
            match entries.get(node_id) {
                Some(entry) if entry.at.elapsed() < self.ttl && entry.cached.boot_id == boot_id => {
                    op();
                    return true;
                }
                Some(entry) if entry.at.elapsed() >= self.ttl => true,
                _ => false,
            }
        };
        if expired {
            self.evict_if_expired(node_id);
        }
        false
    }

    /// Inserts or updates a verified key for `(node_id, boot_id)`.
    pub fn insert(&self, node_id: &str, key: PublicKey, boot_id: &str) {
        let _ = self.insert_with_name(node_id, key, boot_id, None);
    }

    /// Inserts a verified key with optional canonical `node_name`, evicting superseded IDs for that name.
    pub fn insert_with_name(
        &self,
        node_id: &str,
        key: PublicKey,
        boot_id: &str,
        node_name: Option<String>,
    ) -> Vec<String> {
        let mut entries = self.write();
        let preserved_name = node_name.or_else(|| {
            entries
                .get(node_id)
                .filter(|e| e.cached.boot_id == boot_id)
                .and_then(|e| e.cached.node_name.clone())
        });
        let mut evicted_ids = Vec::new();
        if let Some(canonical_name) = preserved_name.as_deref() {
            entries.retain(|other_id, entry| {
                let drop_it = other_id != node_id
                    && entry.cached.node_name.as_deref() == Some(canonical_name);
                if drop_it {
                    evicted_ids.push(other_id.clone());
                }
                !drop_it
            });
        }
        if !entries.contains_key(node_id) && entries.len() >= self.cap {
            let ttl = self.ttl;
            entries.retain(|_, e| e.at.elapsed() < ttl);
            if entries.len() >= self.cap
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.at)
                    .map(|(id, _)| id.clone())
            {
                entries.remove(&oldest);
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

    /// Refreshes `key` and timestamp iff `node_id` is present, unexpired, and matches `boot_id`.
    pub fn refresh_if_present(&self, node_id: &str, key: PublicKey, boot_id: &str) -> bool {
        let mut entries = self.write();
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

    /// Removes any cached key for `node_id`.
    pub fn evict(&self, node_id: &str) {
        self.write().remove(node_id);
    }

    /// Removes `node_id` and every entry bound to `node_name`, returning all evicted IDs.
    pub fn evict_by_id_or_name(&self, node_id: &str, node_name: Option<&str>) -> Vec<String> {
        let mut entries = self.write();
        let mut evicted_ids = Vec::new();
        entries.retain(|id, entry| {
            let drop_it = id == node_id
                || node_name.is_some_and(|n| entry.cached.node_name.as_deref() == Some(n));
            if drop_it {
                evicted_ids.push(id.clone());
            }
            !drop_it
        });
        evicted_ids
    }

    /// Number of entries currently stored.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// True when the cache has no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
