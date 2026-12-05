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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use spawn_cas::{Digest, TreeEntry, TreeEntryKind, TreeMutation, empty_tree_digest};

    use crate::cas_merkle::{CasMerkleStore, D6StoreError};
    use crate::scratch::Scratch;
    use crate::tree_path::TreePath;

    fn segments(path: &str) -> Vec<Vec<u8>> {
        path.split('/')
            .map(|name| name.as_bytes().to_vec())
            .collect()
    }

    /// Puts `bytes` as a `kind` leaf at `path`.
    fn put(store: &CasMerkleStore, path: &str, kind: TreeEntryKind, bytes: &[u8]) -> TreeMutation {
        let (digest, size) = store.put_bytes_blob(bytes).expect("blob");
        TreeMutation::Upsert {
            path: segments(path),
            kind,
            id: digest.as_bytes(),
            size,
        }
    }

    fn file(store: &CasMerkleStore, path: &str, text: &str) -> TreeMutation {
        put(store, path, TreeEntryKind::File, text.as_bytes())
    }

    fn remove(path: &str) -> TreeMutation {
        TreeMutation::Remove {
            path: segments(path),
        }
    }

    /// The oracle: the paths at which the two flattened listings disagree.
    fn flatten_diff(store: &CasMerkleStore, left: &Digest, right: &Digest) -> BTreeSet<TreePath> {
        let left = store.flatten_tree(left).expect("flatten left");
        let right = store.flatten_tree(right).expect("flatten right");
        left.keys()
            .chain(right.keys())
            .filter(|path| left.get(*path) != right.get(*path))
            .map(|path| TreePath::from_bytes(path.clone()))
            .collect()
    }

    /// A base tree, then edits of it: a nested edit, adds in a new and an
    /// old directory, a file and a whole subtree deleted, a mode-only
    /// change, a file that becomes a directory, a directory that becomes a
    /// file, a retargeted symlink, and several at once. `untouched/` is the
    /// same subtree in all of them.
    fn corpus(store: &CasMerkleStore) -> Vec<Digest> {
        let base = store
            .apply_mutations(
                &empty_tree_digest(),
                &[
                    file(store, "README.md", "readme\n"),
                    file(store, "src/lib.rs", "pub mod core;\n"),
                    file(store, "src/core/a.rs", "a\n"),
                    file(store, "src/core/b.rs", "b\n"),
                    file(store, "docs/guide.md", "guide\n"),
                    file(store, "docs/deep/x/y.md", "y\n"),
                    file(store, "tools/gen.py", "gen\n"),
                    file(store, "tools/sub/x.py", "x\n"),
                    file(store, "untouched/n1/n2/leaf.txt", "leaf\n"),
                    file(store, "untouched/top.txt", "top\n"),
                    put(store, "run.sh", TreeEntryKind::File, b"#!/bin/sh\n"),
                    put(store, "link", TreeEntryKind::Symlink, b"docs/guide.md"),
                ],
            )
            .expect("base");
        let edit = |mutations: &[TreeMutation]| {
            store
                .apply_mutations(&base, mutations)
                .expect("edited tree")
        };
        vec![
            base.clone(),
            edit(&[file(store, "src/core/a.rs", "a v2\n")]),
            edit(&[
                file(store, "new/dir/f.rs", "f\n"),
                file(store, "src/core/c.rs", "c\n"),
            ]),
            edit(&[remove("docs/guide.md"), remove("docs/deep")]),
            edit(&[put(
                store,
                "run.sh",
                TreeEntryKind::Executable,
                b"#!/bin/sh\n",
            )]),
            edit(&[
                remove("src/lib.rs"),
                file(store, "src/lib.rs/inner.rs", "inner\n"),
            ]),
            edit(&[file(store, "tools", "now a file\n")]),
            edit(&[put(store, "link", TreeEntryKind::Symlink, b"README.md")]),
            edit(&[
                remove("docs"),
                remove("src/core/b.rs"),
                file(store, "src/core/a.rs", "a v3\n"),
                file(store, "docs2/z.md", "z\n"),
            ]),
        ]
    }

    #[test]
    fn changed_paths_match_a_flatten_diff_for_every_pair() {
        let scratch = Scratch::new("changed-paths");
        let store = CasMerkleStore::open(scratch.join("cas")).expect("open");
        let trees = corpus(&store);
        for left in &trees {
            for right in &trees {
                assert_eq!(
                    store.changed_paths(left, right).expect("changed paths"),
                    flatten_diff(&store, left, right),
                    "{left} -> {right}"
                );
            }
        }
        // What the oracle says, pinned for a few pairs.
        let shown = |left: usize, right: usize| -> Vec<String> {
            let changed = store
                .changed_paths(&trees[left], &trees[right])
                .expect("changed paths");
            changed.iter().map(TreePath::shown).collect()
        };
        assert!(shown(0, 0).is_empty());
        assert_eq!(shown(0, 1), ["src/core/a.rs"]);
        assert_eq!(shown(0, 3), ["docs/deep/x/y.md", "docs/guide.md"]);
        assert_eq!(shown(0, 4), ["run.sh"]);
        assert_eq!(shown(0, 5), ["src/lib.rs", "src/lib.rs/inner.rs"]);
        assert_eq!(shown(6, 0), ["tools", "tools/gen.py", "tools/sub/x.py"]);
    }

    #[test]
    fn equal_subtrees_are_never_read() {
        let scratch = Scratch::new("changed-paths-skip");
        let built = CasMerkleStore::open(scratch.join("cas")).expect("open");
        let trees = corpus(&built);
        let expected = built
            .changed_paths(&trees[0], &trees[8])
            .expect("changed paths");
        let root = built.read_tree_cached(&trees[0]).expect("root");
        let untouched = root
            .entries
            .iter()
            .find(|entry| entry.name == b"untouched")
            .and_then(TreeEntry::digest)
            .expect("untouched/");
        // A fresh store's tree cache is empty: whatever it reads, it reads
        // from disk, where `untouched/` no longer is.
        let fresh = CasMerkleStore::open(scratch.join("cas")).expect("reopen");
        assert!(fresh.cas().remove_object(&untouched).expect("remove"));
        assert_eq!(
            fresh
                .changed_paths(&trees[0], &trees[8])
                .expect("changed paths without untouched/"),
            expected
        );
        assert!(
            fresh.flatten_tree(&trees[0]).is_err(),
            "a full listing reads untouched/"
        );
    }

    #[test]
    fn a_damaged_tree_fails_the_diff_and_stays_on_disk() {
        let scratch = Scratch::new("changed-paths-damaged");
        let built = CasMerkleStore::open(scratch.join("cas")).expect("open");
        let trees = corpus(&built);
        let object = built.cas().object_path(&trees[0]);
        fs::set_permissions(&object, fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::write(&object, b"not the tree this digest names").expect("damage");
        // A fresh store's tree cache is empty, so the root is read from disk.
        let fresh = CasMerkleStore::open(scratch.join("cas")).expect("reopen");
        let error = fresh
            .changed_paths(&trees[0], &trees[1])
            .expect_err("a damaged root fails the diff");
        assert!(
            matches!(&error, D6StoreError::Cas(cas) if cas.is_mismatch()),
            "{error:?}"
        );
        assert_eq!(
            fs::read(&object).expect("the damaged object is still there"),
            b"not the tree this digest names"
        );
    }

    #[test]
    fn diff_tree_entries_matches_flatten_diff_for_every_pair() {
        let scratch = Scratch::new("diff-tree-entries");
        let store = CasMerkleStore::open(scratch.join("cas")).expect("open");
        let trees = corpus(&store);
        for left in &trees {
            let left_flat = store.flatten_tree(left).expect("flatten left");
            for right in &trees {
                let right_flat = store.flatten_tree(right).expect("flatten right");
                let mut expected: Vec<(TreePath, Option<TreeEntry>, Option<TreeEntry>)> = left_flat
                    .keys()
                    .chain(right_flat.keys())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .filter_map(|path| {
                        let l = left_flat.get(path).cloned();
                        let r = right_flat.get(path).cloned();
                        (l != r).then(|| (TreePath::from_bytes(path.clone()), l, r))
                    })
                    .collect();
                expected.sort_by(|(a, _, _), (b, _, _)| a.as_bytes().cmp(b.as_bytes()));
                assert_eq!(
                    store.diff_tree_entries(left, right).expect("diff entries"),
                    expected,
                    "{left} -> {right}"
                );
            }
        }
    }
}
