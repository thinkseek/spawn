//! Crash-only LRU garbage collection by namespace (design §10.3).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::store::remove_missing_ok;
use crate::{Algo, CasError, Digest, Store, is_hex64};

/// Bundles, controller packs, registry packs (`artifact_urls`).
pub const NS_ARTIFACTS: &str = "artifacts";
/// Files of a Layer 0 `base/<commit>/target`, `node_modules`.
pub const NS_BASE_CACHE: &str = "base-cache";
/// Backup chunks (the local store is a cache of the target).
pub const NS_BACKUP: &str = "backup";
/// Data snapshots.
pub const NS_DATA: &str = "data";
/// Coordination records (`spawn-context-v1`, LRU-evictable unless pinned).
pub const NS_CONTEXT: &str = "context";
/// Persistent Merkle tree & snapshot metadata objects (D6, never LRU-evicted).
pub const NS_TREE: &str = "tree";
/// Persistent file & chunk blobs referenced by trees (D6, never LRU-evicted).
pub const NS_BLOB: &str = "blob";

pub(crate) fn is_persistent_namespace(name: &str) -> bool {
    name == NS_TREE || name == NS_BLOB
}

/// Byte quotas by namespace; a namespace without one is never evicted.
pub type Quotas = BTreeMap<String, u64>;

/// Default quotas (`artifacts` 20 GiB, `base-cache` 50 GiB, `context` 1 GiB).
pub fn default_quotas() -> Quotas {
    Quotas::from([
        (NS_ARTIFACTS.to_string(), 20 << 30),
        (NS_BASE_CACHE.to_string(), 50 << 30),
        (NS_CONTEXT.to_string(), 1 << 30),
    ])
}

/// How long an abandoned file in `tmp/` is kept before removal.
pub const TMP_MAX_AGE: Duration = Duration::from_hours(7 * 24);

/// What one [`Store::gc`] pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Objects evicted, oldest use first.
    pub evicted: Vec<Digest>,
    /// Their bytes.
    pub freed_bytes: u64,
    /// Times a pinned object was passed over while its namespace was over quota.
    pub kept_pinned: usize,
    /// Stale entries removed from `tmp/` (and stale pin temporaries).
    pub stale_tmp: usize,
    /// Bytes recorded in each namespace after the pass.
    pub namespace_use: BTreeMap<String, u64>,
    /// What could not be removed, one line each; the pass went on.
    pub errors: Vec<String>,
}

struct AccessRecord {
    digest: Digest,
    path: PathBuf,
    used: SystemTime,
    size: u64,
}

pub(crate) fn visit_access_dir(
    namespace: &Path,
    mut on_record: impl FnMut(Digest, PathBuf, fs::Metadata) -> Result<(), CasError>,
) -> Result<(), CasError> {
    for algo_dir in read_dir_or_empty(namespace)? {
        let Some(algo) = Algo::from_name(&algo_dir.file_name().to_string_lossy()) else {
            continue;
        };
        if !algo_dir.file_type()?.is_dir() {
            continue;
        }
        for record in read_dir_or_empty(&algo_dir.path())? {
            let hex = record.file_name().to_string_lossy().into_owned();
            if !is_hex64(&hex) {
                continue;
            }
            let path = record.path();
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_file()
            {
                on_record(Digest::from_parts(algo, &hex)?, path, meta)?;
            }
        }
    }
    Ok(())
}

impl Store {
    /// Run one crash-only LRU eviction pass across namespaces plus stale temp cleanup.
    pub fn gc(&self, quotas: &Quotas) -> Result<GcReport, CasError> {
        let mut report = GcReport::default();
        self.evict(quotas, &mut report)?;
        let now = self.now();
        let is_stale = |meta: &fs::Metadata| {
            meta.modified()
                .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > TMP_MAX_AGE))
        };
        for entry in read_dir_or_empty(&self.tmp_dir())? {
            if entry.file_name().to_string_lossy() == crate::gc_fence::GC_UNREACH_STATE_FILE {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !is_stale(&meta) {
                continue;
            }
            let removed = if meta.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            match removed {
                Ok(()) => report.stale_tmp += 1,
                Err(e) => report
                    .errors
                    .push(format!("remove {}: {e}", path.display())),
            }
        }
        for owner in read_dir_or_empty(&self.root().join("pins"))? {
            if !owner.file_type()?.is_dir() {
                continue;
            }
            for entry in read_dir_or_empty(&owner.path())? {
                let path = entry.path();
                if entry.file_name().to_string_lossy().starts_with(".pin-")
                    && fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && is_stale(&m))
                {
                    match fs::remove_file(&path) {
                        Ok(()) => report.stale_tmp += 1,
                        Err(e) => report
                            .errors
                            .push(format!("remove {}: {e}", path.display())),
                    }
                }
            }
        }
        Ok(report)
    }

    fn evict(&self, quotas: &Quotas, report: &mut GcReport) -> Result<(), CasError> {
        let _lock = self.lock_gc()?;
        let pinned = self.pinned()?;
        let persistent = self.persistent_digests()?;
        let mut references = self.reference_counts()?;
        for namespace in read_dir_or_empty(&self.root().join("access"))? {
            if !namespace.file_type()?.is_dir() {
                continue;
            }
            let name = namespace.file_name().to_string_lossy().into_owned();
            let mut records = self.records(&namespace.path())?;
            let mut total: u64 = records.iter().map(|r| r.size).sum();
            if let Some(&quota) = quotas.get(&name)
                && !is_persistent_namespace(&name)
            {
                records.sort_by(|l, r| (l.used, &l.digest).cmp(&(r.used, &r.digest)));
                for record in records {
                    if total <= quota {
                        break;
                    }
                    if pinned.contains(&record.digest) {
                        report.kept_pinned += 1;
                        continue;
                    }
                    if persistent.contains(&record.digest) {
                        if let Err(e) = remove_missing_ok(&record.path) {
                            report
                                .errors
                                .push(format!("remove {}: {e}", record.path.display()));
                            continue;
                        }
                        decrement_ref(&mut references, &record.digest);
                        total -= record.size;
                        continue;
                    }
                    let other_refs = references
                        .get(&record.digest)
                        .copied()
                        .unwrap_or(1)
                        .saturating_sub(1);
                    let mut freed = false;
                    if other_refs == 0 {
                        let object = self.object_path(&record.digest);
                        let removal = self
                            .lock_object_repair()
                            .and_then(|_| Ok(remove_missing_ok(&object)?));
                        if let Err(e) = removal {
                            report
                                .errors
                                .push(format!("remove {}: {e}", object.display()));
                            continue;
                        }
                        freed = true;
                    } else if let Err(e) = remove_missing_ok(&record.path) {
                        report
                            .errors
                            .push(format!("remove {}: {e}", record.path.display()));
                        continue;
                    }
                    if freed && let Err(e) = remove_missing_ok(&record.path) {
                        report
                            .errors
                            .push(format!("remove {}: {e}", record.path.display()));
                    }
                    decrement_ref(&mut references, &record.digest);
                    total -= record.size;
                    if freed {
                        report.freed_bytes += record.size;
                        report.evicted.push(record.digest);
                    }
                }
            }
            report.namespace_use.insert(name, total);
        }
        Ok(())
    }

    fn reference_counts(&self) -> Result<BTreeMap<Digest, usize>, CasError> {
        let mut counts = BTreeMap::new();
        for namespace in read_dir_or_empty(&self.root().join("access"))? {
            if !namespace.file_type()?.is_dir() {
                continue;
            }
            visit_access_dir(&namespace.path(), |digest, _, _| {
                *counts.entry(digest).or_insert(0) += 1;
                Ok(())
            })?;
        }
        Ok(counts)
    }

    pub(crate) fn persistent_digests(&self) -> Result<BTreeSet<Digest>, CasError> {
        let mut persistent = BTreeSet::new();
        for name in [NS_TREE, NS_BLOB] {
            visit_access_dir(&self.root().join("access").join(name), |digest, _, _| {
                persistent.insert(digest);
                Ok(())
            })?;
        }
        Ok(persistent)
    }

    fn records(&self, namespace: &Path) -> Result<Vec<AccessRecord>, CasError> {
        let mut records = Vec::new();
        visit_access_dir(namespace, |digest, path, meta| {
            match fs::symlink_metadata(self.object_path(&digest)) {
                Ok(object) if object.is_file() => records.push(AccessRecord {
                    digest,
                    path,
                    used: meta.modified()?,
                    size: object.len(),
                }),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    remove_missing_ok(&path)?;
                }
                Err(e) => return Err(e.into()),
            }
            Ok(())
        })?;
        Ok(records)
    }
}

fn decrement_ref(counts: &mut BTreeMap<Digest, usize>, digest: &Digest) {
    let zero = if let Some(count) = counts.get_mut(digest) {
        *count = count.saturating_sub(1);
        *count == 0
    } else {
        false
    };
    if zero {
        counts.remove(digest);
    }
}

pub(crate) fn read_dir_or_empty(directory: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(directory) {
        Ok(entries) => entries.collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}
