//! The gate's private directory ([`PrivateDirectory`]): removed on drop, or
//! by a halted thread before it parks for good.

use std::path::{Path, PathBuf};

/// A new directory, mode 0700, under the temporary directory; removed on
/// drop. The gate's stdout, stderr and verdict file live in it.
///
/// A halted gate's thread never returns, so it never drops this: the thread
/// removes the directories it holds ([`HELD`]) before it parks for good
/// ([`park_for_good`](super::control::park_for_good)).
pub(super) struct PrivateDirectory(PathBuf);

thread_local! {
    /// The private directories this thread holds, the gate's among them:
    /// a halted gate's thread removes them before it parks for good, since
    /// its group is killed and nothing reads them after.
    static HELD: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl PrivateDirectory {
    /// The directory at `path` (an adopted judging's), held by this thread.
    pub(super) fn adopt(path: PathBuf) -> Self {
        HELD.with(|held| held.borrow_mut().push(path.clone()));
        Self(path)
    }

    #[cfg(test)]
    pub(super) fn create() -> std::io::Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    pub(super) fn create_in(parent: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        // The clock alone is not a nonce: two tests that ask in the same
        // nanosecond (the clock's own resolution under a loaded host) would
        // name one directory and one of them would fail on `AlreadyExists`.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = parent.join(format!(
            "spawn-gate-{}-{nonce:x}-{ordinal}",
            std::process::id()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self::adopt(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        // A directory dropped on another thread than the one that made it
        // stays in that one's list; removing a path already gone is harmless.
        HELD.with(|held| held.borrow_mut().retain(|path| *path != self.0));
        // A judging's gate keeps its files first (P26).
        crate::integrate::judging::keep_gate(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Remove every private directory this thread holds ([`HELD`]): a halted
/// gate's, whose thread never returns to drop it.
pub(super) fn remove_held() {
    for path in HELD.with(|held| std::mem::take(&mut *held.borrow_mut())) {
        let _ = std::fs::remove_dir_all(&path);
    }
}
