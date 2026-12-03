//! The D6 side of sealing: a commit's tree, read from the D6 store, as the
//! [`CommitView`] a handoff is sealed against and the [`Sources`] the
//! pre-gate checks read, and the Merkle diff that gives a packet its
//! `touched` paths.
//!
//! Everything here reads, and keeps what it finds damaged
//! ([`OnDamage::Keep`]): sealing never removes or writes an object of the
//! persistent `tree` and `blob` namespaces.

use std::collections::BTreeSet;

use spawn_cas::{Digest, OnDamage, TreeEntryKind};
use spawn_core::coord::{RepoPath, Sha256};
use spawn_host::CasMerkleStore;
use spawn_postgres::PostgresStore;

use super::invariants::{REGISTRY, RegistryFile, Sources};
use super::seal::{CommitView, Entry};
use crate::coord_cli::cas::digest_of;

/// The tree of one commit in the D6 store.
pub(crate) struct D6Tree<'a> {
    cas: &'a CasMerkleStore,
    root: Digest,
}

/// The record digest of a tree entry's content id.
fn sha_of_id(id: [u8; 32]) -> Result<Sha256, String> {
    Digest::from_raw_sha256(id)
        .to_string()
        .parse()
        .map_err(|error| format!("{error}"))
}

impl<'a> D6Tree<'a> {
    /// The tree of `commit`, through its D6 snapshot record.
    pub(crate) fn of_commit(
        cas: &'a CasMerkleStore,
        store: &PostgresStore,
        commit: &str,
    ) -> Result<Self, String> {
        let row = store
            .get_snapshot_by_oid(commit)
            .map_err(|error| format!("look up the D6 snapshot of {commit}: {error}"))?
            .ok_or_else(|| format!("commit {commit} has no D6 snapshot"))?;
        let root =
            Digest::parse(&row.tree).map_err(|error| format!("the tree of {commit}: {error}"))?;
        Ok(Self { cas, root })
    }

    /// The tree `root` of `cas`.
    #[cfg(test)]
    pub(crate) const fn of_root(cas: &'a CasMerkleStore, root: Digest) -> Self {
        Self { cas, root }
    }

    /// The tree's root digest: what a write-free merge probe
    /// (`spawn_host::predict_conflicts`) compares.
    pub(crate) const fn root(&self) -> &Digest {
        &self.root
    }

    /// The tree of the main that the `base_merged` commit `merge` merged
    /// into a task's branch ([`main_parent`]): what the task's changes are
    /// measured from after it, so the work the merge carried over stays in
    /// them.
    pub(crate) fn merged_main(
        cas: &'a CasMerkleStore,
        store: &PostgresStore,
        merge: &str,
    ) -> Result<Self, String> {
        let row = store
            .get_snapshot_by_oid(merge)
            .map_err(|error| format!("look up the D6 snapshot of {merge}: {error}"))?
            .ok_or_else(|| format!("the merge {merge} has no D6 snapshot"))?;
        let parent = main_parent(merge, &row.parents)?;
        let main = store
            .get_snapshot(parent)
            .map_err(|error| format!("look up the D6 snapshot {parent}: {error}"))?
            .ok_or_else(|| format!("the merge {merge}'s main {parent} has no D6 snapshot"))?;
        let root =
            Digest::parse(&main.tree).map_err(|error| format!("the tree of {parent}: {error}"))?;
        Ok(Self { cas, root })
    }

    /// The paths that differ between this tree and `head`'s: every leaf
    /// added, removed or changed ([`CasMerkleStore::changed_paths`]).
    pub(crate) fn touched(&self, head: &Self) -> Result<BTreeSet<RepoPath>, String> {
        self.cas
            .changed_paths(&self.root, &head.root)
            .map_err(|error| format!("diff the trees: {error}"))?
            .into_iter()
            .map(|path| {
                let text = path
                    .as_str()
                    .ok_or_else(|| format!("the changed path {} is not UTF-8", path.shown()))?;
                RepoPath::new(text).map_err(|error| format!("the changed path {text}: {error}"))
            })
            .collect()
    }

    /// The bytes of the blob `digest`, whole (chunked or not) and verified;
    /// none when the store does not hold it.
    fn read_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>, String> {
        match self.cas.cas().read_blob_with(digest, OnDamage::Keep) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(format!("read {digest}: {error}")),
        }
    }
}

/// The main a `base_merged` merge (the commit `merge`, with the snapshot
/// parents `parents`) took in: its second parent (a merge of main into a
/// branch has the branch first). A merge with one parent is refused,
/// never read as its own base.
pub(crate) fn main_parent<'p>(merge: &str, parents: &'p [String]) -> Result<&'p str, String> {
    match parents {
        [_, main, ..] => Ok(main.as_str()),
        _ => Err(format!("the base_merged commit {merge} has no main parent")),
    }
}

impl CommitView for D6Tree<'_> {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        let mut tree = self.root.clone();
        let names: Vec<&str> = path.as_str().split('/').collect();
        for (index, name) in names.iter().enumerate() {
            let listing = self
                .cas
                .read_tree_cached_with(&tree, OnDamage::Keep)
                .map_err(|error| format!("read the tree of {path}: {error}"))?;
            let Ok(found) = listing
                .entries
                .binary_search_by(|entry| entry.name.as_slice().cmp(name.as_bytes()))
            else {
                return Ok(None);
            };
            let entry = &listing.entries[found];
            let last = index + 1 == names.len();
            match (entry.kind, last) {
                (TreeEntryKind::File | TreeEntryKind::Executable, true) => {
                    return sha_of_id(entry.id).map(|blob| Some(Entry::Blob(blob)));
                }
                (TreeEntryKind::Dir, true) => return Ok(Some(Entry::Directory)),
                (TreeEntryKind::Symlink, true) => return Ok(Some(Entry::Symlink)),
                (TreeEntryKind::Gitlink, true) => return Ok(Some(Entry::Gitlink)),
                (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
                (TreeEntryKind::Symlink, false) => {
                    return Ok(Some(Entry::ThroughSymlink));
                }
                // A file where a directory would be: nothing is below it.
                (
                    TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Gitlink,
                    false,
                ) => {
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String> {
        match self
            .cas
            .cas()
            .read_blob_with(&digest_of(digest), OnDamage::Keep)
        {
            Ok(_) => Ok(true),
            Err(error)
                if error.is_not_found()
                    || error.is_mismatch()
                    || matches!(error, spawn_cas::CasError::CorruptIndex { .. }) =>
            {
                Ok(false)
            }
            Err(error) => Err(format!("verify {digest}: {error}")),
        }
    }
}

impl Sources for D6Tree<'_> {
    /// Any object of the store by its digest: a protected list is the same
    /// object as the scenarios directory's file in a D6 tree, or as the
    /// copy a contract put in the context namespace.
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        self.read_blob(&digest_of(digest))
    }

    /// The registry the tree holds. What the tree holds there is the
    /// worker's own ([`RegistryFile::Unreadable`]: none, no file, or an
    /// object the store itself no longer holds); only the store failing
    /// to read at all is an error.
    fn registry(&self) -> Result<RegistryFile, String> {
        let path = RepoPath::new(REGISTRY).map_err(|error| error.to_string())?;
        Ok(match self.entry(&path)? {
            Some(Entry::Blob(blob)) => match self.read_blob(&digest_of(&blob))? {
                Some(bytes) => RegistryFile::Bytes(bytes),
                None => {
                    RegistryFile::Unreadable(format!("the store holds no `{REGISTRY}` ({blob})"))
                }
            },
            Some(other) => {
                RegistryFile::Unreadable(format!("`{REGISTRY}` is {}, not a file", other.kind()))
            }
            None => RegistryFile::Unreadable(format!("the tree holds no `{REGISTRY}`")),
        })
    }
}
