use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct TestScratch(pub(crate) PathBuf);

impl TestScratch {
    pub(crate) fn new(prefix: &str, tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let dir = base.join(format!(
            "spawn-{prefix}-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("scratch {}: {e}", dir.display()));
        Self(dir)
    }

    pub(crate) fn short(prefix: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = if Path::new("/tmp").is_dir() {
            std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
        } else {
            std::env::temp_dir()
        };
        for _ in 0..32 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("{prefix}-{}-{n}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create scratch {}: {e}", dir.display()),
            }
        }
        panic!("could not allocate short scratch under {}", root.display())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Deref for TestScratch {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for TestScratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
