//! Host GC plan resolution, candidate discovery, and descriptor-based removal.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::Serialize;

use super::super::releases::{DIR_FLAGS, same_entry};
use super::{Candidate, D6_STATE_DIR, GcKind, Mounts, Protected, Site, Ttls, is_transcript};
use crate::config::env_value;
use crate::storage::is_cachedir_tagged;

const DEFAULT_RAM_ROOT: &str = "/dev/shm";
const SYSTEM_TMP: &str = "/tmp";
const TEMP_DIRS: [&str; 2] = ["/tmp", "/var/tmp"];
const PROTECTED_VARS: [&str; 7] = [
    "SPAWN_D6_TMPFS_ROOT",
    "SPAWN_D6_CAS_DIR",
    "SPAWN_WORKSPACE_ROOT",
    "SPAWN_RSI_DIR",
    "SPAWN_BACKUP_DIR",
    "FLEET_PG",
    "PGDATA",
];
const SPAWN_PREFIXES: [&str; 2] = ["spawn-", ".spawn-"];
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const OWNER_RWX: u32 = 0o700;

// --- Options & Plan Resolution ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gc) struct HostFlags {
    pub(in crate::gc) ram_root: Option<PathBuf>,
    pub(in crate::gc) tmp_root: Option<PathBuf>,
    pub(in crate::gc) worktree_root: Option<PathBuf>,
    pub(in crate::gc) ttl: Ttls,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum RamRoot {
    Swept(PathBuf),
    Unavailable(RamAbsence),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum RamAbsence {
    Missing,
    NotRamBacked,
    Unverifiable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gc) struct HostPlan {
    pub(in crate::gc) ram: RamRoot,
    pub(in crate::gc) tmp_roots: Vec<PathBuf>,
    pub(in crate::gc) worktree_root: Option<PathBuf>,
    pub(in crate::gc) ttl: Ttls,
    pub(in crate::gc) protected: Protected,
}

impl HostFlags {
    pub(in crate::gc) fn resolve(
        &self,
        rsi_dir: &Path,
        mounts: &Mounts,
    ) -> Result<HostPlan, String> {
        let ram = match &self.ram_root {
            Some(dir) => {
                let root = real_dir(dir, "--ram-root")?;
                match mounts.ram_backed(&root) {
                    Some(true) => RamRoot::Swept(root),
                    Some(false) => {
                        return Err(format!(
                            "--ram-root {} is not on tmpfs or ramfs: only memory is the RAM tier",
                            dir.display()
                        ));
                    }
                    None => {
                        return Err(format!(
                            "--ram-root {}: this host has no mount list to show it is in memory",
                            dir.display()
                        ));
                    }
                }
            }
            None => match fs::canonicalize(DEFAULT_RAM_ROOT) {
                Err(_) => RamRoot::Unavailable(RamAbsence::Missing),
                Ok(root) => match mounts.ram_backed(&root) {
                    Some(true) if root.is_dir() => RamRoot::Swept(root),
                    Some(_) => RamRoot::Unavailable(RamAbsence::NotRamBacked),
                    None => RamRoot::Unavailable(RamAbsence::Unverifiable),
                },
            },
        };
        let tmp_roots = if let Some(dir) = &self.tmp_root {
            vec![in_temp_dir(real_dir(dir, "--tmp-root")?)?]
        } else {
            let mut roots: Vec<PathBuf> = env_value("TMPDIR")
                .map(PathBuf::from)
                .into_iter()
                .chain([PathBuf::from(SYSTEM_TMP)])
                .filter(|d| d.is_absolute())
                .filter_map(|d| fs::canonicalize(d).ok())
                .filter(|d| d.is_dir())
                .collect();
            roots.sort();
            roots.dedup();
            roots
        };
        let worktree_root = self
            .worktree_root
            .as_deref()
            .map(|d| real_dir(d, "--worktree-root"))
            .transpose()?;
        let mut protected_paths: Vec<PathBuf> = PROTECTED_VARS
            .iter()
            .filter_map(|n| env_value(n))
            .map(|v| PathBuf::from(v.trim()))
            .filter(|p| p.is_absolute())
            .chain([rsi_dir.to_path_buf()])
            .map(|p| spawn_host::canonical_root(&p))
            .collect();
        protected_paths.sort();
        protected_paths.dedup();
        Ok(HostPlan {
            ram,
            tmp_roots,
            worktree_root,
            ttl: self.ttl,
            protected: Protected(protected_paths),
        })
    }
}

fn real_dir(dir: &Path, flag: &str) -> Result<PathBuf, String> {
    let root = fs::canonicalize(dir).map_err(|err| format!("{flag} {}: {err}", dir.display()))?;
    if !root.is_dir() {
        return Err(format!("{flag} {} is not a directory", dir.display()));
    }
    Ok(root)
}

fn in_temp_dir(root: PathBuf) -> Result<PathBuf, String> {
    let inside = TEMP_DIRS
        .iter()
        .map(PathBuf::from)
        .chain(env_value("TMPDIR").map(PathBuf::from))
        .chain([std::env::temp_dir()])
        .filter_map(|d| fs::canonicalize(d).ok())
        .any(|d| root.starts_with(d));
    if inside {
        Ok(root)
    } else {
        Err(format!(
            "--tmp-root {} is in no temporary directory (/tmp, /var/tmp, TMPDIR): only scratch \
             there is swept",
            root.display()
        ))
    }
}

// --- Candidate Discovery ---

struct ListedEntry {
    name: String,
    path: PathBuf,
    meta: fs::Metadata,
    parent: PathBuf,
    parent_id: (u64, u64),
}

impl ListedEntry {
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

pub(super) fn find(plan: &HostPlan, warnings: &mut Vec<String>) -> Vec<Candidate> {
    let mut found = Vec::new();
    let spawn_named = |n: &str| SPAWN_PREFIXES.iter().any(|p| n.starts_with(p));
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
            let shape = entry.meta.file_type();
            let kind = if shape.is_dir() && entry.name.contains("-pg") && holds_cluster(&entry.path)
            {
                Some(GcKind::OrphanPostgresCluster)
            } else if spawn_named(&entry.name) && (shape.is_dir() || shape.is_symlink()) {
                Some(GcKind::ExpiredScratchDir)
            } else if spawn_named(&entry.name)
                && shape.is_file()
                && Path::new(&entry.name)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("log"))
            {
                Some(GcKind::StaleRunnerLog)
            } else {
                None
            };
            if let Some(kind) = kind {
                found.push(entry.into_candidate(kind, Site::Tmp));
            }
        }
    }
    if let Some(root) = &plan.worktree_root {
        let checkouts = match checkout_site(root) {
            Some(site) => vec![(root.clone(), site)],
            None => entries(root, warnings)
                .into_iter()
                .filter(|e| e.meta.is_dir())
                .filter_map(|e| checkout_site(&e.path).map(|s| (e.path, s)))
                .collect(),
        };
        for (checkout, site) in checkouts {
            for entry in entries(&checkout, warnings) {
                let named = entry.name == "target" || entry.name.starts_with("target-");
                let shape = entry.meta.file_type();
                if named
                    && (shape.is_symlink() || (shape.is_dir() && is_cachedir_tagged(&entry.path)))
                {
                    found.push(entry.into_candidate(GcKind::StaleWorktreeTarget, site.clone()));
                }
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

fn holds_cluster(dir: &Path) -> bool {
    let is_cluster = |d: &Path| {
        fs::read_dir(d).is_ok_and(|names| {
            names.flatten().any(|e| {
                let n = e.file_name();
                n == "PG_VERSION" || n.to_str().is_some_and(|s| s.starts_with(".s.PGSQL."))
            })
        })
    };
    is_cluster(dir)
        || fs::read_dir(dir).is_ok_and(|names| {
            names
                .flatten()
                .any(|e| e.file_type().is_ok_and(|s| s.is_dir()) && is_cluster(&e.path()))
        })
}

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

fn entries(dir: &Path, warnings: &mut Vec<String>) -> Vec<ListedEntry> {
    let (meta, names) = match fs::metadata(dir).and_then(|m| Ok((m, fs::read_dir(dir)?))) {
        Ok(listed) => listed,
        Err(err) => {
            warnings.push(format!("host gc: cannot list {}: {err}", dir.display()));
            return Vec::new();
        }
    };
    let parent_id = (meta.dev(), meta.ino());
    names
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let path = dir.join(&name);
            let meta = fs::symlink_metadata(&path).ok()?;
            Some(ListedEntry {
                name,
                path,
                meta,
                parent: dir.to_path_buf(),
                parent_id,
            })
        })
        .collect()
}

// --- Descriptor-Based Removal ---

#[derive(Debug)]
pub(in crate::gc) enum Removal {
    Moved,
    Failed(String),
}

fn open_at(dir: &File, name: &OsStr, flags: OFlags) -> rustix::io::Result<File> {
    rustix::fs::openat(dir, name, flags, Mode::empty()).map(File::from)
}

fn is_id(file: &File, id: (u64, u64)) -> bool {
    file.metadata()
        .is_ok_and(|meta| (meta.dev(), meta.ino()) == id)
}

pub(super) fn remove(candidate: &Candidate, uid: u32) -> Result<(), Removal> {
    let name = candidate.path.file_name().ok_or(Removal::Moved)?;
    let parent = File::open(&candidate.parent).map_err(|_| Removal::Moved)?;
    if !is_id(&parent, candidate.parent_id) {
        return Err(Removal::Moved);
    }
    let judged = (candidate.meta.dev(), candidate.meta.ino());
    let failed = |err: Errno| Removal::Failed(format!("{}: {err}", candidate.path.display()));
    if !candidate.meta.is_dir() {
        let file = open_at(&parent, name, FILE_FLAGS).map_err(|_| Removal::Moved)?;
        if !is_id(&file, judged) {
            return Err(Removal::Moved);
        }
        return rustix::fs::unlinkat(&parent, name, AtFlags::empty()).map_err(failed);
    }
    let dir = open_at(&parent, name, DIR_FLAGS).map_err(|_| Removal::Moved)?;
    if !is_id(&dir, judged) {
        return Err(Removal::Moved);
    }
    let root = rustix::fs::fstat(&dir).map_err(failed)?;
    empty(&dir, &root, uid, &candidate.path).map_err(Removal::Failed)?;
    if !open_at(&parent, name, DIR_FLAGS).is_ok_and(|again| is_id(&again, judged)) {
        return Err(Removal::Failed(format!(
            "{}: emptied, but its name no longer holds it: what is there now is left",
            candidate.path.display()
        )));
    }
    let removed = rustix::fs::unlinkat(&parent, name, AtFlags::REMOVEDIR).map_err(failed);
    drop(dir);
    removed
}

fn empty(dir: &File, root: &Stat, uid: u32, shown: &Path) -> Result<(), String> {
    let failed = |err: Errno| format!("{}: {err}", shown.display());
    let mode = dir
        .metadata()
        .map_err(|err| format!("{}: {err}", shown.display()))?
        .permissions()
        .mode();
    if mode & OWNER_RWX != OWNER_RWX {
        dir.set_permissions(Permissions::from_mode(mode | OWNER_RWX))
            .map_err(|err| format!("{}: {err}", shown.display()))?;
    }
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name().to_owned();
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    for name in names {
        let entry_name = OsStr::from_bytes(name.as_bytes());
        let path = shown.join(entry_name);
        let err_at = |err: Errno| format!("{}: {err}", path.display());
        if is_transcript(&path) {
            return Err(format!("{} is a transcript: never removed", path.display()));
        }
        let stat = match rustix::fs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(Errno::NOENT) => continue,
            Err(err) => return Err(err_at(err)),
        };
        if stat.st_dev != root.st_dev {
            return Err(format!("{} is on another filesystem", path.display()));
        }
        if stat.st_uid != uid {
            return Err(format!("{} is another user's", path.display()));
        }
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::empty()).map_err(err_at)?;
            continue;
        }
        if name.as_bytes() == D6_STATE_DIR.as_bytes() {
            return Err(format!("{} is a D6 store's: never removed", path.display()));
        }
        let child = open_at(dir, entry_name, DIR_FLAGS).map_err(err_at)?;
        let opened = rustix::fs::fstat(&child).map_err(err_at)?;
        if (opened.st_dev, opened.st_ino, opened.st_uid) != (stat.st_dev, stat.st_ino, uid) {
            return Err(format!("{} changed while it was removed", path.display()));
        }
        empty(&child, root, uid, &path)?;
        if !open_at(dir, entry_name, DIR_FLAGS).is_ok_and(|again| same_entry(&again, &stat)) {
            return Err(format!(
                "{}: emptied, but its name no longer holds it: what is there now is left",
                path.display()
            ));
        }
        let removed = rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR);
        drop(child);
        removed.map_err(err_at)?;
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::gc) struct Judged(Candidate);

#[cfg(test)]
impl Judged {
    pub(in crate::gc) fn now(path: &Path) -> Self {
        let parent = path.parent().expect("a parent");
        let parent_meta = fs::metadata(parent).expect("stat the parent");
        Self(Candidate {
            kind: GcKind::ExpiredScratchDir,
            site: Site::Tmp,
            parent: parent.to_path_buf(),
            parent_id: (parent_meta.dev(), parent_meta.ino()),
            path: path.to_path_buf(),
            meta: fs::symlink_metadata(path).expect("stat the entry"),
        })
    }

    pub(in crate::gc) fn remove(&self, uid: u32) -> Result<(), Removal> {
        remove(&self.0, uid)
    }
}
