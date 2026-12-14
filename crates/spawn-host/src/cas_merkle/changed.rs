//! [`CasMerkleStore::changed_paths`]: the leaf paths that differ between two
//! trees, found by walking both at once and skipping every subtree whose
//! digest is the same on both sides. Drift classification asks it twice per
//! open task on each landing (what main changed, what the task changed), so
//! its cost has to follow the size of the change; a diff of two
//! [`CasMerkleStore::flatten_tree`] listings reads both trees whole. It
//! reads trees only and writes nothing: a damaged tree object fails the
//! call and is left in place ([`OnDamage::Keep`]), never removed.

use std::collections::BTreeSet;
use std::sync::Arc;

use spawn_cas::{Digest, OnDamage, Tree, TreeEntry, TreeEntryKind};

use super::{CasMerkleStore, D6StoreError, join_rel};
use crate::tree_path::TreePath;

pub(crate) type DiffTreeEntry = (TreePath, Option<TreeEntry>, Option<TreeEntry>);

impl CasMerkleStore {
    /// The leaf paths (files, executables, symlinks, gitlinks) whose entry
    /// differs between the trees `left` and `right`: added, removed, or
    /// changed in kind, content or size. Exactly the paths at which the two
    /// [`flatten_tree`](Self::flatten_tree) listings disagree, so a
    /// directory replaced by a file yields the file's path and every leaf
    /// that was below the directory. A subtree with the same digest on both
    /// sides is never read.
    pub fn changed_paths(
        &self,
        left: &Digest,
        right: &Digest,
    ) -> Result<BTreeSet<TreePath>, D6StoreError> {
        let mut changed = BTreeSet::new();
        self.walk_diff_subtrees(&[], Some(left), Some(right), &mut |path, _, _| {
            changed.insert(TreePath::from_bytes(path));
            Ok(())
        })?;
        Ok(changed)
    }

    /// The differing leaf entries between `left` and `right`, sorted by
    /// `TreePath::as_bytes()`, skipping every subtree with identical digest on
    /// both sides. Each element is `(path, left_leaf, right_leaf)`.
    pub(crate) fn diff_tree_entries(
        &self,
        left: &Digest,
        right: &Digest,
    ) -> Result<Vec<DiffTreeEntry>, D6StoreError> {
        let mut diffs = Vec::new();
        self.walk_diff_subtrees(&[], Some(left), Some(right), &mut |path, l, r| {
            diffs.push((TreePath::from_bytes(path), l.cloned(), r.cloned()));
            Ok(())
        })?;
        diffs.sort_by(|(a, _, _), (b, _, _)| a.as_bytes().cmp(b.as_bytes()));
        Ok(diffs)
    }

    /// Walks subtrees below `prefix` and invokes `on_diff` for each leaf path
    /// whose entry differs between `left` and `right`.
    fn walk_diff_subtrees(
        &self,
        prefix: &[u8],
        left: Option<&Digest>,
        right: Option<&Digest>,
        on_diff: &mut impl FnMut(
            Vec<u8>,
            Option<&TreeEntry>,
            Option<&TreeEntry>,
        ) -> Result<(), D6StoreError>,
    ) -> Result<(), D6StoreError> {
        if left == right {
            return Ok(());
        }
        let left = self.read_opt_tree(left)?;
        let right = self.read_opt_tree(right)?;
        // Both entry lists are sorted by name: walk them as one merge.
        let (mut lefts, mut rights) = (left.entries.iter(), right.entries.iter());
        let (mut next_left, mut next_right) = (lefts.next(), rights.next());
        loop {
            let (name, left_entry, right_entry) = match (next_left, next_right) {
                (None, None) => break,
                (Some(l), Some(r)) if l.name == r.name => {
                    next_left = lefts.next();
                    next_right = rights.next();
                    (&l.name, Some(l), Some(r))
                }
                (Some(l), Some(r)) if l.name < r.name => {
                    next_left = lefts.next();
                    (&l.name, Some(l), None)
                }
                (Some(l), None) => {
                    next_left = lefts.next();
                    (&l.name, Some(l), None)
                }
                (_, Some(r)) => {
                    next_right = rights.next();
                    (&r.name, None, Some(r))
                }
            };
            let path = join_rel(prefix, name);
            self.diff_entries(path, left_entry, right_entry, on_diff)?;
        }
        Ok(())
    }

    /// Reports the leaf paths at and below `path` where the entries the two
    /// sides hold there differ. Equal entries, equal subtrees included, are
    /// skipped whole.
    fn diff_entries(
        &self,
        path: Vec<u8>,
        left: Option<&TreeEntry>,
        right: Option<&TreeEntry>,
        on_diff: &mut impl FnMut(
            Vec<u8>,
            Option<&TreeEntry>,
            Option<&TreeEntry>,
        ) -> Result<(), D6StoreError>,
    ) -> Result<(), D6StoreError> {
        if left == right {
            return Ok(());
        }
        let left_dir = subtree(left)?;
        let right_dir = subtree(right)?;
        if left_dir.is_some() || right_dir.is_some() {
            self.walk_diff_subtrees(&path, left_dir.as_ref(), right_dir.as_ref(), on_diff)?;
        }
        let left_leaf = leaf(left);
        let right_leaf = leaf(right);
        if left_leaf != right_leaf {
            on_diff(path, left_leaf, right_leaf)?;
        }
        Ok(())
    }

    /// The tree `digest` names, or the empty tree when there is none.
    fn read_opt_tree(&self, digest: Option<&Digest>) -> Result<Arc<Tree>, D6StoreError> {
        digest.map_or_else(
            || Ok(Arc::new(Tree::default())),
            |digest| self.read_tree_arc_with(digest, OnDamage::Keep),
        )
    }
}

/// The entry, when it is a leaf (anything but a directory).
fn leaf(entry: Option<&TreeEntry>) -> Option<&TreeEntry> {
    entry.filter(|e| e.kind != TreeEntryKind::Dir)
}

/// The subtree a directory entry names; `None` for a leaf or no entry.
fn subtree(entry: Option<&TreeEntry>) -> Result<Option<Digest>, D6StoreError> {
    entry
        .filter(|e| e.kind == TreeEntryKind::Dir)
        .map(|e| {
            e.digest()
                .ok_or_else(|| D6StoreError::InvalidInput("dir without digest".to_string()))
        })
        .transpose()
}
