//! Where the host sweep looks and what it takes there, by name and shape
//! alone: Spawn's scratch directories at the top of the RAM root; Spawn's
//! scratch directories and runner logs, and PostgreSQL test clusters, at
//! the top of a tmp root; the build directories of the checkouts under the
//! worktree root. Nothing else is ever a candidate, and a file in the RAM
//! root never is (a POSIX shared memory object lives there as one).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::storage::is_cachedir_tagged;

use super::options::{HostPlan, RamRoot};
use super::verdict::{Candidate, GcKind, Site};

/// The names Spawn gives its scratch at the top of a root.
const SPAWN_PREFIXES: [&str; 2] = ["spawn-", ".spawn-"];

/// A runner log's extension (in any case).
const LOG_EXTENSION: &str = "log";

/// In a name, a PostgreSQL test cluster's (`/tmp/*-pg*`).
const PG_INFIX: &str = "-pg";

/// A cluster's data directory holds this file.
const PG_VERSION: &str = "PG_VERSION";

/// A cluster's socket directory holds `.s.PGSQL.<port>` and its lock.
const PG_SOCKET_PREFIX: &str = ".s.PGSQL.";

/// A checkout's build directory: `target`, or `target-<anything>`.
const TARGET: &str = "target";
const TARGET_PREFIX: &str = "target-";

/// The candidates `plan` names, by path within each root.
pub(super) fn find(plan: &HostPlan, warnings: &mut Vec<String>) -> Vec<Candidate> {
    let mut found = Vec::new();
    if let RamRoot::Swept(root) = &plan.ram {
        for entry in entries(root, warnings) {
            let shape = entry.meta.file_type();
            if spawn_named(&entry.name) && (shape.is_dir() || shape.is_symlink()) {
                found.push(entry.into_candidate(GcKind::ExpiredRamScratch, Site::Ram));
            }
        }
    }
    for root in &plan.tmp_roots {
        for entry in entries(root, warnings) {
            if let Some(kind) = tmp_kind(&entry) {
                found.push(entry.into_candidate(kind, Site::Tmp));
            }
        }
    }
    if let Some(root) = &plan.worktree_root {
        for (checkout, site) in checkouts(root, warnings) {
            for entry in entries(&checkout, warnings) {
                let named = entry.name == TARGET || entry.name.starts_with(TARGET_PREFIX);
                let shape = entry.meta.file_type();
                let build = shape.is_dir() && is_cachedir_tagged(&entry.path);
                if named && (shape.is_symlink() || build) {
                    found.push(entry.into_candidate(GcKind::StaleWorktreeTarget, site.clone()));
                }
            }
        }
    }
    found.sort_by(|left, right| left.path.cmp(&right.path));
    found
}

/// What a tmp root's entry is a candidate as, if anything.
fn tmp_kind(entry: &Entry) -> Option<GcKind> {
    let shape = entry.meta.file_type();
    let spawn = spawn_named(&entry.name);
    if shape.is_dir() && entry.name.contains(PG_INFIX) && holds_cluster(&entry.path) {
        Some(GcKind::OrphanPostgresCluster)
    } else if spawn && (shape.is_dir() || shape.is_symlink()) {
        Some(GcKind::ExpiredScratchDir)
    } else if spawn && shape.is_file() && is_log(&entry.name) {
        Some(GcKind::StaleRunnerLog)
    } else {
        None
    }
}

fn is_log(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(LOG_EXTENSION))
}

fn spawn_named(name: &str) -> bool {
    SPAWN_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether `dir`, or a directory just below it, is a PostgreSQL cluster's
/// data or socket directory.
fn holds_cluster(dir: &Path) -> bool {
    let is_cluster = |dir: &Path| {
        fs::read_dir(dir).is_ok_and(|names| {
            names.flatten().any(|entry| {
                let name = entry.file_name();
                name == PG_VERSION
                    || name
                        .to_str()
                        .is_some_and(|n| n.starts_with(PG_SOCKET_PREFIX))
            })
        })
    };
    is_cluster(dir)
        || fs::read_dir(dir).is_ok_and(|names| {
            names.flatten().any(|entry| {
                entry.file_type().is_ok_and(|shape| shape.is_dir()) && is_cluster(&entry.path())
            })
        })
}

/// The checkouts under the worktree root: the root itself when it is one,
/// else each directory at its top that is one.
fn checkouts(root: &Path, warnings: &mut Vec<String>) -> Vec<(PathBuf, Site)> {
    if let Some(site) = checkout_site(root) {
        return vec![(root.to_path_buf(), site)];
    }
    entries(root, warnings)
        .into_iter()
        .filter(|entry| entry.meta.is_dir())
        .filter_map(|entry| checkout_site(&entry.path).map(|site| (entry.path, site)))
        .collect()
}

/// What `dir` is by its `.git`: a file makes a linked worktree, a
/// directory a main checkout, anything else no checkout.
fn checkout_site(dir: &Path) -> Option<Site> {
    let meta = fs::symlink_metadata(dir.join(".git")).ok()?;
    if meta.is_file() {
        Some(Site::Worktree {
            checkout: dir.to_path_buf(),
        })
    } else if meta.is_dir() {
        Some(Site::MainCheckout)
    } else {
        None
    }
}

/// One entry at the top of a directory, as listed.
struct Entry {
    name: String,
    path: PathBuf,
    meta: fs::Metadata,
    parent: PathBuf,
    parent_id: (u64, u64),
}

impl Entry {
    fn into_candidate(self, kind: GcKind, site: Site) -> Candidate {
        Candidate {
            kind,
            site,
            parent: self.parent,
            parent_id: self.parent_id,
            path: self.path,
            meta: self.meta,
        }
    }
}

/// The entries at the top of `dir` (canonical) whose names are text, each
/// with its own metadata (no symlink followed). A directory that cannot be
/// read is warned about and holds none.
fn entries(dir: &Path, warnings: &mut Vec<String>) -> Vec<Entry> {
    let listed = fs::metadata(dir).and_then(|meta| Ok((meta, fs::read_dir(dir)?)));
    let (meta, names) = match listed {
        Ok(listed) => listed,
        Err(err) => {
            warnings.push(format!("host gc: cannot list {}: {err}", dir.display()));
            return Vec::new();
        }
    };
    let parent_id = (meta.dev(), meta.ino());
    names
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let path = dir.join(&name);
            let meta = fs::symlink_metadata(&path).ok()?;
            Some(Entry {
                name,
                path,
                meta,
                parent: dir.to_path_buf(),
                parent_id,
            })
        })
        .collect()
}
