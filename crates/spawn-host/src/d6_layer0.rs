//! Pure-Rust Layer 0 directory materializer over [`CasMerkleStore`] with
//! optional incremental hard-linking from a non-CAS nearest layer.

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_cas::Digest;

use crate::cas_merkle::{CasMerkleStore, D6StoreError};
use crate::root::canonical_root;

static LAYER0_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// How [`materialize_layer0`] handles a pre-existing destination path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExistingDestPolicy {
    /// Fail if `dest_dir` already exists on disk (default fail-closed mode).
    #[default]
    Fail,
    /// Return immediately with `reused_existing_dest = true` if `dest_dir` exists as a directory.
    ReuseIfPresent,
    /// Materialize in a fresh staging directory and atomically swap out any existing directory.
    Replace,
}

/// Configuration for [`materialize_layer0`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Layer0Options<'a> {
    /// Optional `(nearest_tree, nearest_dir)` pair for non-CAS hard-link reuse.
    pub nearest: Option<(&'a Digest, &'a Path)>,
    /// Policy when `dest_dir` already exists.
    pub if_exists: ExistingDestPolicy,
}

/// Summary returned by [`materialize_layer0`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layer0MaterializeReport {
    /// Root `spawn-tree-v1` digest that was materialized.
    pub tree: Digest,
    /// Canonical path to the published target directory.
    pub dest_dir: PathBuf,
    /// Files streamed fresh from CAS objects.
    pub files_written: usize,
    /// Unchanged files hard-linked from `nearest_dir` (never from `<cas>/objects`).
    pub hardlinked_from_nearest: usize,
    /// Symbolic links created.
    pub symlinks_written: usize,
    /// Subdirectories created (`040000`).
    pub dirs_created: usize,
    /// Gitlink submodule mount points (`160000`) created as empty `0755` directories.
    pub gitlinks_materialized: usize,
    /// True when an existing immutable destination directory was reused as-is.
    pub reused_existing_dest: bool,
}

impl Layer0MaterializeReport {
    fn empty(tree: Digest, dest_dir: PathBuf, reused_existing_dest: bool) -> Self {
        Self {
            tree,
            dest_dir,
            files_written: 0,
            hardlinked_from_nearest: 0,
            symlinks_written: 0,
            dirs_created: 0,
            gitlinks_materialized: 0,
            reused_existing_dest,
        }
    }
}

struct StageGuard(Option<PathBuf>);
impl Drop for StageGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn bad_dest(msg: impl Into<String>) -> D6StoreError {
    D6StoreError::InvalidInput(msg.into())
}

fn stage_path(parent: &Path, tag: &str) -> PathBuf {
    let seq = LAYER0_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".d6-layer0-{tag}-{}-{seq}", std::process::id()))
}

/// Materialize a canonical `spawn-tree-v1` `tree` into `dest_dir` using atomic staging + `rename`.
pub fn materialize_layer0(
    store: &CasMerkleStore,
    tree: &Digest,
    dest_dir: &Path,
    options: &Layer0Options<'_>,
) -> Result<Layer0MaterializeReport, D6StoreError> {
    let dest_name = dest_dir
        .file_name()
        .ok_or_else(|| bad_dest("dest_dir has no final component"))?;
    let raw_parent = match dest_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => return Err(bad_dest("dest_dir must have a parent directory")),
    };
    if fs::symlink_metadata(dest_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(bad_dest("layer0 destination cannot be a symlink"));
    }
    fs::create_dir_all(raw_parent)?;
    let parent_canon = canonical_root(raw_parent);
    let dest_canon = parent_canon.join(dest_name);
    let cas_canon = canonical_root(store.cas().root());
    if dest_canon == cas_canon || dest_canon.starts_with(&cas_canon) {
        return Err(bad_dest(
            "layer0 destination directory must not reside inside CAS root",
        ));
    }
    if let Some(early) = check_existing_dest(&dest_canon, tree, options.if_exists)? {
        return Ok(early);
    }

    let stage_dir = stage_path(&parent_canon, "stage");
    fs::create_dir(&stage_dir)?;
    fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o755))?;
    let mut guard = StageGuard(Some(stage_dir.clone()));

    let (nearest_tree, nearest_dir) = options.nearest.unzip();
    let mat = store.materialize_tree(tree, &stage_dir, nearest_dir, nearest_tree)?;
    let mut report = Layer0MaterializeReport {
        tree: tree.clone(),
        dest_dir: dest_canon.clone(),
        files_written: mat.files_written,
        hardlinked_from_nearest: mat.hardlinked_from_prev,
        symlinks_written: mat.symlinks_written,
        dirs_created: mat.dirs_created,
        gitlinks_materialized: mat.gitlinks_skipped,
        reused_existing_dest: false,
    };
    publish_staged_dir(
        &stage_dir,
        &dest_canon,
        &parent_canon,
        options.if_exists,
        &mut guard,
        &mut report,
    )?;
    Ok(report)
}

fn check_existing_dest(
    dest_canon: &Path,
    tree: &Digest,
    policy: ExistingDestPolicy,
) -> Result<Option<Layer0MaterializeReport>, D6StoreError> {
    let meta = match fs::symlink_metadata(dest_canon) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() {
        return Err(bad_dest("layer0 destination cannot be a symlink"));
    }
    if policy == ExistingDestPolicy::Fail {
        return Err(bad_dest(format!(
            "layer0 destination {} already exists",
            dest_canon.display()
        )));
    }
    if !meta.is_dir() {
        return Err(bad_dest(format!(
            "layer0 destination {} exists and is not a directory",
            dest_canon.display()
        )));
    }
    Ok((policy == ExistingDestPolicy::ReuseIfPresent)
        .then(|| Layer0MaterializeReport::empty(tree.clone(), dest_canon.to_path_buf(), true)))
}

fn publish_staged_dir(
    stage_dir: &Path,
    dest_canon: &Path,
    parent_canon: &Path,
    policy: ExistingDestPolicy,
    guard: &mut StageGuard,
    report: &mut Layer0MaterializeReport,
) -> Result<(), D6StoreError> {
    match policy {
        ExistingDestPolicy::Fail => {
            fs::rename(stage_dir, dest_canon)?;
            guard.0 = None;
        }
        ExistingDestPolicy::ReuseIfPresent => match fs::rename(stage_dir, dest_canon) {
            Ok(()) => guard.0 = None,
            Err(err) => {
                if fs::symlink_metadata(dest_canon)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                {
                    *report = Layer0MaterializeReport::empty(
                        report.tree.clone(),
                        dest_canon.to_path_buf(),
                        true,
                    );
                    return Ok(());
                }
                return Err(err.into());
            }
        },
        ExistingDestPolicy::Replace => {
            let backup = stage_path(parent_canon, "old");
            let had_existing = match fs::symlink_metadata(dest_canon) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
                    fs::rename(dest_canon, &backup)?;
                    true
                }
                Ok(_) => {
                    return Err(bad_dest(
                        "existing layer0 destination must be a non-symlink directory",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if let Err(err) = fs::rename(stage_dir, dest_canon) {
                if had_existing {
                    let _ = fs::rename(&backup, dest_canon);
                }
                return Err(err.into());
            }
            guard.0 = None;
            if had_existing {
                let _ = fs::remove_dir_all(&backup);
            }
        }
    }
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent_canon)?
        .sync_all()?;
    Ok(())
}
