//! Temporary test scratch directory removed on drop (kept if the thread is panicking).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn next_path(parent: &Path, prefix: &str) -> PathBuf {
    let ordinal = NEXT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!("{prefix}-{}-{ordinal}", std::process::id()))
}

/// Unique scratch directory removed on drop unless the current thread is panicking.
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    /// Create `<temp_dir>/<prefix>-<pid>-<n>`.
    ///
    /// # Panics
    /// Panics if the directory cannot be created.
    pub fn new(prefix: &str) -> Self {
        Self::new_in(&std::env::temp_dir(), prefix)
    }

    /// Create `<parent>/<prefix>-<pid>-<n>`, clearing any stale directory first.
    ///
    /// # Panics
    /// Panics if the directory cannot be created.
    pub fn new_in(parent: &Path, prefix: &str) -> Self {
        let path = next_path(parent, prefix);
        let _ = remove_tree(&path);
        std::fs::create_dir_all(&path)
            .unwrap_or_else(|e| panic!("create the scratch {}: {e}", path.display()));
        Self { path }
    }

    /// Create an exclusive mode-`0700` scratch under `parent` without pre-removing collisions.
    ///
    /// # Panics
    /// Panics if no unique directory can be created within 32 attempts.
    pub fn new_exclusive_in(parent: &Path, prefix: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt as _;
        for _ in 0..32 {
            let path = next_path(parent, prefix);
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self { path },
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create the exclusive scratch {}: {e}", path.display()),
            }
        }
        panic!(
            "could not allocate a unique exclusive scratch under {}",
            parent.display()
        )
    }

    /// Scratch directory path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("the failed test's scratch is kept: {}", self.path.display());
        } else if let Err(e) = remove_tree(&self.path) {
            eprintln!("cannot remove the scratch {}: {e}", self.path.display());
        }
    }
}

/// Remove `path` recursively, relaxing read-only directories if needed; missing path is `Ok(())`.
pub fn remove_tree(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            make_writable(path);
            match std::fs::remove_dir_all(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        }
    }
}

fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let _ = std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(meta.permissions().mode() | 0o700),
    );
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
}
