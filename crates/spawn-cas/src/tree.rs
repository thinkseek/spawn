//! `tree_sha256_v1`: deterministic SHA-256 digest of a directory's regular files.

use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use crate::digest::to_hex;

/// File names skipped for `registry` only (cargo lock files).
pub const TREE_SKIP_REGISTRY: [&str; 2] = [".package-cache", ".package-cache-mutate"];

/// The digest of `dir`, skipping files whose name is in `skip`.
pub fn tree_sha256_v1(dir: &Path, skip: &[&str]) -> std::io::Result<String> {
    let mut files = Vec::new();
    walk(dir, Path::new(""), skip, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Sha256::new();
    for (relative, path) in files {
        all.update(to_hex(&Sha256::digest(std::fs::read(&path)?)).as_bytes());
        all.update(b"  ");
        all.update(&relative);
        all.update(b"\n");
    }
    Ok(to_hex(&all.finalize()))
}

/// The scenario set's digest; `None` when the directory cannot be read whole.
pub fn scenarios_sha256(dir: &Path) -> Option<String> {
    tree_sha256_v1(dir, &[]).ok()
}

/// The `registry` value of a cargo registry directory.
pub fn registry_sha256(dir: &Path) -> std::io::Result<String> {
    tree_sha256_v1(dir, &TREE_SKIP_REGISTRY)
}

fn walk(
    dir: &Path,
    relative: &Path,
    skip: &[&str],
    files: &mut Vec<(Vec<u8>, PathBuf)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = relative.join(entry.file_name());
        if kind.is_dir() {
            walk(&entry.path(), &name, skip, files)?;
        } else if kind.is_file()
            && !skip
                .iter()
                .any(|s| entry.file_name().as_bytes() == s.as_bytes())
        {
            files.push((name.as_os_str().as_bytes().to_vec(), entry.path()));
        }
    }
    Ok(())
}
