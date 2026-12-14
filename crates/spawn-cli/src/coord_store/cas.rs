//! D6 `context` namespace CAS wrapper (`ContextCas`) and `ReplayCache` adapter.

#[cfg(test)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use spawn_cas::{CAS_MARKER, CasError, Digest, NS_CONTEXT, OnDamage, Store};
use spawn_core::coord::{Canonical, Sha256};
use spawn_core::node_proto::grant::CONTEXT_PACK_MAX_BYTES;

const PIN_OWNER: &str = "context";

fn pin_name(task: i64) -> String {
    format!("task-{task}")
}

fn replay_pin(stream: &str) -> String {
    let digest = Sha256::of(stream.as_bytes()).to_string();
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    format!("replay-{}", &hex[..16])
}

pub(crate) struct ContextCas {
    store: Store,
}

pub(crate) fn digest_of(sha: &Sha256) -> Digest {
    Digest::from_raw_sha256(*sha.as_bytes())
}

fn sha_of(digest: &Digest) -> Result<Sha256, String> {
    digest
        .to_string()
        .parse()
        .map_err(|e| format!("{digest}: {e}"))
}

impl ContextCas {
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

    pub(crate) fn open(dir: &Path) -> Result<Self, String> {
        if !dir.join(CAS_MARKER).is_file() {
            return Err(format!("{} is not a D6 store", dir.display()));
        }
        Store::open(dir)
            .map(Self::new)
            .map_err(|e| format!("open the D6 store at {}: {e}", dir.display()))
    }

    pub(crate) const fn new(store: Store) -> Self {
        Self { store }
    }

    pub(crate) fn root(&self) -> &Path {
        self.store.root()
    }

    pub(crate) fn put<R: Canonical>(&self, record: &R) -> Result<Sha256, String> {
        self.put_bytes(&record.encode().map_err(|e| e.to_string())?)
    }

    pub(crate) fn put_bytes(&self, bytes: &[u8]) -> Result<Sha256, String> {
        let digest = self
            .store
            .put_bytes(NS_CONTEXT, bytes)
            .map_err(|e| format!("put into the context store: {e}"))?;
        let sha = sha_of(&digest)?;
        if sha != Sha256::of(bytes) {
            return Err(format!("the context store named {sha} for other bytes"));
        }
        Ok(sha)
    }

    pub(crate) fn get(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        self.get_bounded(digest, CONTEXT_PACK_MAX_BYTES)
    }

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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", record.display())),
        }
        match self
            .store
            .read_with_bounded(&key, OnDamage::Keep, max_bytes)
        {
            Ok(bytes) => {
                self.store
                    .touch(NS_CONTEXT, &key)
                    .map_err(|e| format!("record a use of {digest}: {e}"))?;
                Ok(Some(bytes))
            }
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) if e.is_mismatch() => Err(format!(
                "the context store holds {digest} damaged (its bytes hash to another digest): \
                 it is left as it is, and nothing is read from it"
            )),
            Err(CasError::TooLarge { size, max, .. }) => Err(format!(
                "the context store holds {digest} as {size} bytes, over the {max} there is room \
                 for: nothing of it is read"
            )),
            Err(e) => Err(format!("read {digest} from the context store: {e}")),
        }
    }

    pub(crate) fn pin_task(&self, task: i64, digests: &[Sha256]) -> Result<(), String> {
        let adding: Vec<Digest> = digests.iter().map(digest_of).collect();
        self.store
            .pin_add(PIN_OWNER, &pin_name(task), &adding)
            .map_err(|e| format!("pin task {task}'s records: {e}"))
    }

    #[cfg(test)]
    pub(crate) fn pinned(&self, task: i64) -> Result<BTreeSet<Digest>, String> {
        let path = self.pin_path(&pin_name(task));
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text.lines().filter_map(|l| Digest::parse(l).ok()).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    pub(crate) fn unpin_task(&self, task: i64) -> Result<(), String> {
        self.store
            .unpin(PIN_OWNER, &pin_name(task))
            .map_err(|e| format!("unpin task {task}'s records: {e}"))
    }

    pub(crate) fn pinned_tasks(&self) -> Result<Vec<(i64, SystemTime)>, String> {
        let names = self
            .store
            .pin_names(PIN_OWNER)
            .map_err(|e| format!("list the context pins: {e}"))?;
        let mut tasks = Vec::new();
        for name in names {
            let Some(task) = name
                .strip_prefix("task-")
                .and_then(|id| id.parse::<i64>().ok())
            else {
                continue;
            };
            let written = std::fs::metadata(self.pin_path(&name))
                .and_then(|m| m.modified())
                .map_err(|e| format!("the pin of task {task}: {e}"))?;
            tasks.push((task, written));
        }
        Ok(tasks)
    }

    fn pin_path(&self, name: &str) -> PathBuf {
        self.store.root().join("pins").join(PIN_OWNER).join(name)
    }
}

impl spawn_postgres::ReplayCache for ContextCas {
    fn load(&self, stream: &str) -> Option<Vec<u8>> {
        let text = std::fs::read_to_string(self.pin_path(&replay_pin(stream))).ok()?;
        let digest: Sha256 = text.lines().next()?.parse().ok()?;
        self.get(&digest).ok().flatten()
    }

    fn save(&self, stream: &str, bytes: &[u8]) -> Result<(), String> {
        let digest = self.put_bytes(bytes)?;
        self.store
            .pin(PIN_OWNER, &replay_pin(stream), &[digest_of(&digest)])
            .map_err(|e| format!("pin the replay checkpoint: {e}"))
    }
}
