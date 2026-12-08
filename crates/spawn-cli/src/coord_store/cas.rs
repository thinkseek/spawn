//! The `context` namespace of the D6 store ([`NS_CONTEXT`]): where the
//! canonical `spawn-context-v1` bytes of coordination records are kept for
//! distribution, beside the log that is their truth.
//!
//! A record goes in by [`ContextCas::put`], whose digest is checked against
//! the record's own; an open task's records are pinned under
//! `pins/context/task-<id>` ([`ContextCas::pin_task`]) and unpinned when it
//! closes. Nothing here touches the D6 `tree` or `blob` namespaces: a
//! record that is evicted is rebuilt from the control log (e.g. via
//! `spawn context show`).

#[cfg(test)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use spawn_cas::{CAS_MARKER, CasError, Digest, NS_CONTEXT, OnDamage, Store};
use spawn_core::coord::{Canonical, Sha256};
use spawn_core::node_proto::grant::CONTEXT_PACK_MAX_BYTES;

/// The pin owner of every task's records.
const PIN_OWNER: &str = "context";

/// The pin name of task `task`'s records.
fn pin_name(task: i64) -> String {
    format!("task-{task}")
}

/// The pin name of the replay checkpoint of `stream`
/// ([`spawn_postgres::ReplayCache`]): `replay-` and 16 hex digits of the
/// stream name's digest, never `task-`, so the closed-task sweep leaves it.
fn replay_pin(stream: &str) -> String {
    let digest = Sha256::of(stream.as_bytes()).to_string();
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    format!("replay-{}", &hex[..16])
}

/// The D6 store, read and written in its `context` namespace only.
pub(crate) struct ContextCas {
    store: Store,
}

/// The store's [`Digest`] of a record digest: the same 32 bytes.
pub(crate) fn digest_of(sha: &Sha256) -> Digest {
    Digest::from_raw_sha256(*sha.as_bytes())
}

/// The record digest of a store [`Digest`]: the same text.
fn sha_of(digest: &Digest) -> Result<Sha256, String> {
    digest
        .to_string()
        .parse()
        .map_err(|error| format!("{digest}: {error}"))
}

impl ContextCas {
    /// Where the store is: `dir` when given, else the D6 store of the host
    /// (`SPAWN_D6_CAS_DIR`, or `<SPAWN_WORKSPACE_ROOT>/.d6/cas`).
    pub(crate) fn locate(dir: Option<&str>) -> Result<PathBuf, String> {
        if let Some(dir) = dir {
            return Ok(PathBuf::from(dir));
        }
        let config = crate::config::D6RuntimeConfig::from_env()?;
        if let Some(dir) = config.cas_dir.clone() {
            return Ok(dir);
        }
        crate::config::workspace_root_dir()
            .map(|root| config.effective_cas_dir(&root))
            .ok_or_else(|| {
                "no D6 store: pass --cas-dir <dir> or set SPAWN_D6_CAS_DIR or SPAWN_WORKSPACE_ROOT"
                    .to_string()
            })
    }

    /// The store at `dir`, which must already be one: a missing or
    /// unmarked directory is refused, never made.
    pub(crate) fn open(dir: &Path) -> Result<Self, String> {
        if !dir.join(CAS_MARKER).is_file() {
            return Err(format!("{} is not a D6 store", dir.display()));
        }
        Store::open(dir)
            .map(Self::new)
            .map_err(|error| format!("open the D6 store at {}: {error}", dir.display()))
    }

    /// The `context` namespace of `store`.
    pub(crate) const fn new(store: Store) -> Self {
        Self { store }
    }

    /// Root directory of the backing D6 CAS store.
    pub(crate) fn root(&self) -> &Path {
        self.store.root()
    }

    /// Put `record`'s canonical bytes in, as their digest.
    pub(crate) fn put<R: Canonical>(&self, record: &R) -> Result<Sha256, String> {
        let bytes = record.encode().map_err(|error| error.to_string())?;
        self.put_bytes(&bytes)
    }

    /// Put `bytes` in (a record's canonical bytes, or a list a record
    /// names), as their digest.
    pub(crate) fn put_bytes(&self, bytes: &[u8]) -> Result<Sha256, String> {
        let digest = self
            .store
            .put_bytes(NS_CONTEXT, bytes)
            .map_err(|error| format!("put into the context store: {error}"))?;
        let sha = sha_of(&digest)?;
        if sha != Sha256::of(bytes) {
            return Err(format!("the context store named {sha} for other bytes"));
        }
        Ok(sha)
    }

    /// The bytes of the context record `digest`, verified, and their use
    /// recorded in `context`; none when the `context` namespace does not
    /// hold it (evicted, never put, or an object only another namespace
    /// stores: a D6 tree or blob is never read through here). Within what
    /// the largest pack a node takes could hold
    /// ([`CONTEXT_PACK_MAX_BYTES`]); a caller with a tighter budget asks
    /// for that instead ([`Self::get_bounded`]).
    pub(crate) fn get(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        self.get_bounded(digest, CONTEXT_PACK_MAX_BYTES)
    }

    /// [`Self::get`] within `max_bytes`: an object the store holds larger
    /// than that is an error and not one byte of it is read, so a budget
    /// bounds the read before anything is allocated. Membership is
    /// checked before a byte is read or a use recorded. Bytes that do not
    /// hash to `digest` are an error and stay as they are: nothing is
    /// removed from here, since another namespace may record a use of the
    /// object or publish it again between any check and an unlink, and
    /// only the store's synchronized writers replace objects.
    pub(crate) fn get_bounded(
        &self,
        digest: &Sha256,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        let key = digest_of(digest);
        let record = self.store.access_path(NS_CONTEXT, &key);
        match std::fs::symlink_metadata(&record) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(format!("{}: not a use record", record.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", record.display())),
        }
        match self
            .store
            .read_with_bounded(&key, OnDamage::Keep, max_bytes)
        {
            Ok(bytes) => {
                self.store
                    .touch(NS_CONTEXT, &key)
                    .map_err(|error| format!("record a use of {digest}: {error}"))?;
                Ok(Some(bytes))
            }
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) if error.is_mismatch() => Err(format!(
                "the context store holds {digest} damaged (its bytes hash to another digest): \
                 it is left as it is, and nothing is read from it"
            )),
            Err(CasError::TooLarge { size, max, .. }) => Err(format!(
                "the context store holds {digest} as {size} bytes, over the {max} there is room \
                 for: nothing of it is read"
            )),
            Err(error) => Err(format!("read {digest} from the context store: {error}")),
        }
    }

    /// Pin `digests` for task `task`, beside what its pin already names: an
    /// open task's records are never evicted. The store reads the pin,
    /// unions them in and replaces it under one hold of its pin lock
    /// ([`Store::pin_add`]), so two writers at once keep both additions.
    pub(crate) fn pin_task(&self, task: i64, digests: &[Sha256]) -> Result<(), String> {
        let adding: Vec<Digest> = digests.iter().map(digest_of).collect();
        self.store
            .pin_add(PIN_OWNER, &pin_name(task), &adding)
            .map_err(|error| format!("pin task {task}'s records: {error}"))
    }

    /// The digests task `task`'s pin names; none when it has no pin. A line
    /// that does not parse pins nothing, as the store reads it. What a
    /// test reads of a pin; the store itself unions a pin under its own
    /// lock ([`Store::pin_add`]).
    #[cfg(test)]
    pub(crate) fn pinned(&self, task: i64) -> Result<BTreeSet<Digest>, String> {
        let path = self.pin_path(task);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text
                .lines()
                .filter_map(|line| Digest::parse(line).ok())
                .collect()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(error) => Err(format!("read {}: {error}", path.display())),
        }
    }

    /// Unpin task `task`'s records, once it is closed: they may be evicted
    /// and written again from the log.
    pub(crate) fn unpin_task(&self, task: i64) -> Result<(), String> {
        self.store
            .unpin(PIN_OWNER, &pin_name(task))
            .map_err(|error| format!("unpin task {task}'s records: {error}"))
    }

    /// Every task with a pin, and when its pin was last written.
    pub(crate) fn pinned_tasks(&self) -> Result<Vec<(i64, SystemTime)>, String> {
        let names = self
            .store
            .pin_names(PIN_OWNER)
            .map_err(|error| format!("list the context pins: {error}"))?;
        let mut tasks = Vec::new();
        for name in names {
            let Some(task) = name
                .strip_prefix("task-")
                .and_then(|id| id.parse::<i64>().ok())
            else {
                continue;
            };
            let written = std::fs::metadata(self.pin_path(task))
                .and_then(|meta| meta.modified())
                .map_err(|error| format!("the pin of task {task}: {error}"))?;
            tasks.push((task, written));
        }
        Ok(tasks)
    }

    fn pin_path(&self, task: i64) -> PathBuf {
        self.store
            .root()
            .join("pins")
            .join(PIN_OWNER)
            .join(pin_name(task))
    }
}

/// The episode replay's checkpoint, kept in the `context` namespace and
/// pinned by its stream's name: a cache, so whatever goes wrong reading it
/// (no pin, an evicted or damaged object) reads as none, and the replay
/// folds the whole stream. A new checkpoint replaces the pin, and the one
/// before may then be evicted.
impl spawn_postgres::ReplayCache for ContextCas {
    fn load(&self, stream: &str) -> Option<Vec<u8>> {
        let path = self
            .store
            .root()
            .join("pins")
            .join(PIN_OWNER)
            .join(replay_pin(stream));
        let text = std::fs::read_to_string(path).ok()?;
        let digest: Sha256 = text.lines().next()?.parse().ok()?;
        self.get(&digest).ok().flatten()
    }

    fn save(&self, stream: &str, bytes: &[u8]) -> Result<(), String> {
        let digest = self.put_bytes(bytes)?;
        self.store
            .pin(PIN_OWNER, &replay_pin(stream), &[digest_of(&digest)])
            .map_err(|error| format!("pin the replay checkpoint: {error}"))
    }
}
