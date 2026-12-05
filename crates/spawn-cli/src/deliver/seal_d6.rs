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
use super::seal::{CommitView, Entry, MAX_SEAL_BLOB_BYTES, fits};
use crate::coord_store::cas::digest_of;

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

    /// The bytes of the blob `digest`, whole (chunked or not) and
    /// verified, within [`MAX_SEAL_BLOB_BYTES`]: none when the store does
    /// not hold it. Streamed into a capped writer, never read whole
    /// first, so an object larger than anything a seal reads — whatever
    /// a tree entry said of it — is an error here and never this
    /// process's memory.
    fn read_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>, String> {
        let mut read = Capped::within(MAX_SEAL_BLOB_BYTES);
        let streamed = self
            .cas
            .cas()
            .stream_blob_with(digest, &mut read, OnDamage::Keep);
        if read.over {
            return Err(format!(
                "the store holds {digest} larger than the {MAX_SEAL_BLOB_BYTES} bytes a seal \
                 reads"
            ));
        }
        match streamed {
            Ok(_) => Ok(Some(read.bytes)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(format!("read {digest}: {error}")),
        }
    }
}

/// What a blob is streamed into while it is read: at most `cap` bytes,
/// and a write past that is refused rather than held, so a blob larger
/// than its tree entry says is never kept whole.
struct Capped {
    bytes: Vec<u8>,
    cap: usize,
    /// Set once a write would have gone past the cap.
    over: bool,
}

impl Capped {
    /// A writer taking at most `cap` bytes.
    const fn within(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            over: false,
        }
    }
}

impl std::io::Write for Capped {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(buffer.len()) > self.cap {
            self.over = true;
            return Err(std::io::Error::other(format!(
                "more than {} bytes",
                self.cap
            )));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a blob is streamed into when only whether the store holds it
/// matters: nothing is kept, and `over` is set once more than `cap` bytes
/// have come through, so verifying an object never allocates its bytes
/// however large it turns out to be.
struct BoundedSink {
    seen: u64,
    cap: u64,
    /// Set once more than `cap` bytes came through.
    over: bool,
}

impl BoundedSink {
    /// A sink taking at most `cap` bytes.
    fn within(cap: usize) -> Self {
        Self {
            seen: 0,
            cap: u64::try_from(cap).unwrap_or(u64::MAX),
            over: false,
        }
    }
}

impl std::io::Write for BoundedSink {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let coming = u64::try_from(buffer.len()).unwrap_or(u64::MAX);
        if self.seen.saturating_add(coming) > self.cap {
            self.over = true;
            return Err(std::io::Error::other(format!(
                "more than {} bytes",
                self.cap
            )));
        }
        self.seen = self.seen.saturating_add(coming);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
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

impl D6Tree<'_> {
    /// What the tree holds at `path`, with the entry's own byte size (`0`
    /// where an entry has none): the one walk of the tree that
    /// [`CommitView::entry`] and the registry read both take, so a file's
    /// size is known before a byte of it is read.
    fn lookup(&self, path: &RepoPath) -> Result<Option<(Entry, u64)>, String> {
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
                    // Told from the entry's own size, so a file larger
                    // than a seal reads is never looked up in the store.
                    if !fits(entry.size, MAX_SEAL_BLOB_BYTES) {
                        return Ok(Some((Entry::Oversized(entry.size), entry.size)));
                    }
                    return sha_of_id(entry.id).map(|blob| Some((Entry::Blob(blob), entry.size)));
                }
                (TreeEntryKind::Dir, true) => return Ok(Some((Entry::Directory, entry.size))),
                (TreeEntryKind::Symlink, true) => return Ok(Some((Entry::Symlink, entry.size))),
                (TreeEntryKind::Gitlink, true) => return Ok(Some((Entry::Gitlink, entry.size))),
                (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
                (TreeEntryKind::Symlink, false) => {
                    return Ok(Some((Entry::ThroughSymlink, entry.size)));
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
}

impl CommitView for D6Tree<'_> {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        Ok(self.lookup(path)?.map(|(entry, _)| entry))
    }

    /// Streamed through a sink that keeps nothing ([`BoundedSink`]): a
    /// blob is verified without its bytes ever being held, so an object
    /// the tree understated the size of cannot fill this process.
    ///
    /// Only a store that hands the whole object over verifies it. Every
    /// other answer — the object gone, its bytes hashing to another
    /// address, a corrupt index, more bytes than a seal reads — is the
    /// host's own error ([`super::seal::SealRefusal::Store`], tried again
    /// on a later pass), never the worker's forgery: a D6 tree's entry is
    /// the store's own record of what it holds, so a blob missing under
    /// it is the store's loss and no fault of the handoff that cites it.
    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String> {
        let mut seen = BoundedSink::within(MAX_SEAL_BLOB_BYTES);
        let streamed =
            self.cas
                .cas()
                .stream_blob_with(&digest_of(digest), &mut seen, OnDamage::Keep);
        if seen.over {
            return Err(format!(
                "the store holds {digest} larger than the {MAX_SEAL_BLOB_BYTES} bytes a seal \
                 cites, whatever the tree says of it"
            ));
        }
        match streamed {
            Ok(_) => Ok(true),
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

    /// The registry the tree holds, within [`MAX_SEAL_BLOB_BYTES`] as the
    /// git side reads it. What the tree holds there is the worker's own
    /// ([`RegistryFile::Unreadable`]: none, no file, or one larger than a
    /// seal reads — told from the entry's own size before a byte is read,
    /// and from the bytes themselves while they are streamed, so a size
    /// that understated a chunked blob holds nothing whole either). A
    /// store that cannot hand over a blob the tree holds a file entry for
    /// is the host's own error, as a mirror git cannot read is: the pass
    /// tries again instead of refusing the return.
    fn registry(&self) -> Result<RegistryFile, String> {
        let path = RepoPath::new(REGISTRY).map_err(|error| error.to_string())?;
        let blob = match self.lookup(&path)? {
            Some((Entry::Blob(blob), _)) => blob,
            // Over the cap by its own entry's size: nothing of it read.
            Some((Entry::Oversized(size), _)) => {
                return Ok(RegistryFile::Unreadable(format!(
                    "`{REGISTRY}` is {size} bytes in the tree, over the {MAX_SEAL_BLOB_BYTES} a \
                     seal reads"
                )));
            }
            Some((other, _)) => {
                return Ok(RegistryFile::Unreadable(format!(
                    "`{REGISTRY}` is {}, not a file",
                    other.kind()
                )));
            }
            None => {
                return Ok(RegistryFile::Unreadable(format!(
                    "the tree holds no `{REGISTRY}`"
                )));
            }
        };
        let mut read = Capped::within(MAX_SEAL_BLOB_BYTES);
        let streamed =
            self.cas
                .cas()
                .stream_blob_with(&digest_of(&blob), &mut read, OnDamage::Keep);
        if read.over {
            return Ok(RegistryFile::Unreadable(format!(
                "`{REGISTRY}` holds more than the {MAX_SEAL_BLOB_BYTES} bytes a seal reads, \
                 whatever the tree says of it"
            )));
        }
        match streamed {
            Ok(_) => Ok(RegistryFile::Bytes(read.bytes)),
            // The tree holds a file entry there, so a store that does not
            // hold its bytes has lost them: the same error the git side
            // gives for a mirror it cannot read.
            Err(error) if error.is_not_found() => {
                Err(format!("the store holds no `{REGISTRY}` ({blob})"))
            }
            Err(error) => Err(format!(
                "read `{REGISTRY}` ({blob}) from the store: {error}"
            )),
        }
    }
}
