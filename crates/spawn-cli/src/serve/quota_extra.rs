//! Zero-TOCTOU read-only loader for external gateway quota snapshots (`SPAWN_QUOTA_EXTRA_DIR`).

use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use spawn_core::quota_view::QuotaExtraSnapshot;

pub(super) const QUOTA_EXTRA_DIR_ENV: &str = "SPAWN_QUOTA_EXTRA_DIR";
pub(super) const QUOTA_EXTRA_STALE_MS: i64 = 10 * 60 * 1_000;
const MAX_EXTRA_FILES: usize = 16;
const MAX_EXTRA_FILE_BYTES: u64 = 64 * 1024;

pub(super) struct ExtraQuotaRead {
    pub(super) fresh: Vec<QuotaExtraSnapshot>,
    pub(super) stale_sources: Vec<String>,
}

pub(super) fn read_extra_quotas_from_env(now_ms: i64) -> ExtraQuotaRead {
    match crate::config::process_var_os(QUOTA_EXTRA_DIR_ENV).filter(|d| !d.is_empty()) {
        Some(dir) => read_extra_quotas_dir(Path::new(&dir), now_ms),
        None => ExtraQuotaRead {
            fresh: Vec::new(),
            stale_sources: Vec::new(),
        },
    }
}

pub(super) fn read_extra_quotas_dir(dir: &Path, now_ms: i64) -> ExtraQuotaRead {
    let (mut fresh, mut stale_sources) = (Vec::new(), Vec::new());
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|x| x == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    paths.sort();
    paths.truncate(MAX_EXTRA_FILES);
    for path in paths {
        let Some(snap) = read_snapshot_no_follow(&path) else {
            continue;
        };
        let age = now_ms.saturating_sub(snap.generated_at_ms);
        if age > QUOTA_EXTRA_STALE_MS || snap.generated_at_ms > now_ms + 5 * 60 * 1_000 {
            stale_sources.push(snap.source);
        } else {
            fresh.push(snap);
        }
    }
    stale_sources.sort();
    stale_sources.dedup();
    ExtraQuotaRead {
        fresh,
        stale_sources,
    }
}

fn read_snapshot_no_follow(path: &Path) -> Option<QuotaExtraSnapshot> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let flags = rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NONBLOCK;
        opts.custom_flags(flags.bits().cast_signed());
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_EXTRA_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_EXTRA_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_EXTRA_FILE_BYTES {
        return None;
    }
    serde_json::from_slice::<QuotaExtraSnapshot>(&buf)
        .ok()
        .filter(QuotaExtraSnapshot::is_valid)
}
