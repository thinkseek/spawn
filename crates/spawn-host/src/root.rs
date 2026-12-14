//! Symlink-resolved workspace root canonicalization (`realpath -m`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::{Component, Path, PathBuf};

/// Resolve symlinks on the existing prefix of `path` and lexically normalize any missing tail.
pub fn canonical_root(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |here| here.join(path))
    };
    let mut resolved = PathBuf::new();
    let mut missing = 0_usize;
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if resolved.pop() {
                    missing = missing.saturating_sub(1);
                } else if !resolved.has_root() {
                    resolved.push(component);
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                resolved.push(component);
                if missing > 0 {
                    missing += 1;
                } else if let Ok(real) = std::fs::canonicalize(&resolved) {
                    resolved = real;
                } else if matches!(component, Component::Normal(_)) {
                    missing = 1;
                }
            }
        }
    }
    resolved
}

pub(crate) fn legacy_workspace(root: &Path, branch: &str, directory: &Path) -> Option<PathBuf> {
    if branch.is_empty() {
        return None;
    }
    let mut old_root = directory;
    for _ in Path::new(branch).components() {
        old_root = old_root.parent()?;
    }
    (old_root.join(branch) == directory && canonical_root(old_root) == root)
        .then(|| root.join(branch))
}
