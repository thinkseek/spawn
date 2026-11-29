#![cfg(test)]
//! `spawn gc` on scratch trees: the shared fixtures, and the production
//! items the topic files reach through `super::`.

mod artifacts;
mod options;
mod releases;

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use spawn_postgres::ActiveRemoteJobRefs;

use super::artifacts::sweep_artifacts;
use super::blobs::confirm_still_expired_before_delete;
use super::options::parse_args;
use super::releases::sweep_releases;
use super::trash::GC_TRASH_PREFIX;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spawn_gc_test_{}_{}_{}",
            label,
            std::process::id(),
            unique
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn set_old_mtime(path: &Path, age_secs: u64) {
    let target = SystemTime::now() - Duration::from_secs(age_secs);
    let file = OpenOptions::new()
        .read(true)
        .open(path)
        .expect("open for mtime");
    file.set_modified(target).expect("set_modified");
}

fn write_file(path: &Path, body: &[u8], age_secs: Option<u64>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, body).expect("write file");
    if let Some(age) = age_secs {
        set_old_mtime(path, age);
    }
}

fn create_release(rsi: &Path, tag: &str, with_web_extracted: bool, age_secs: Option<u64>) {
    let rel = rsi.join("releases").join(tag);
    write_file(&rel.join("spawn"), b"bin", age_secs);
    if with_web_extracted {
        let web_ex = rsi.join("web-extracted").join(tag);
        write_file(&web_ex.join("index.html"), b"<html/>", age_secs);
        if let Some(age) = age_secs {
            set_old_mtime(&web_ex, age);
        }
    }
    if let Some(age) = age_secs {
        set_old_mtime(&rel, age);
    }
}
