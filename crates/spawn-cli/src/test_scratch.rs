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
        // Prefer /tmp for short Unix-socket paths (SUN_LEN); fall back to
        // TMPDIR when /tmp exists but is read-only in restricted sandboxes.
        let mut roots: Vec<PathBuf> = Vec::new();
        if Path::new("/tmp").is_dir() {
            roots.push(PathBuf::from("/tmp"));
        }
        let temp = std::env::temp_dir();
        if !roots.contains(&temp) {
            roots.push(temp);
        }
        for root in roots {
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            for _ in 0..32 {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = root.join(format!("{prefix}-{}-{n}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e)
                        if e.kind() == std::io::ErrorKind::PermissionDenied
                            || e.raw_os_error() == Some(30) // EROFS
                        =>
                    {
                        break;
                    }
                    Err(e) => panic!("create scratch {}: {e}", dir.display()),
                }
            }
        }
        panic!("could not allocate short scratch under any temporary root")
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
