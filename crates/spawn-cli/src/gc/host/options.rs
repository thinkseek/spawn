//! The host sweep's options: its flags as given ([`HostFlags`], parsed with
//! the rest of `spawn gc`'s) and the plan they resolve to on this host
//! ([`HostPlan`]): canonical roots, each checked for what it must be (the
//! RAM root in memory, a tmp root in a temporary directory), their TTLs,
//! and the configured Spawn directories, which are never swept.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::env_value;

use super::rules::{Mounts, Protected, Ttls};

/// The RAM root when no `--ram-root` is given, if it is in memory.
const DEFAULT_RAM_ROOT: &str = "/dev/shm";

/// The tmp roots when no `--tmp-root` is given: `TMPDIR`, and this.
const SYSTEM_TMP: &str = "/tmp";

/// The temporary directories a `--tmp-root` must be in, beside `TMPDIR`
/// and the platform's own ([`std::env::temp_dir`]): only scratch there is
/// swept, never a home or a project.
const TEMP_DIRS: [&str; 2] = ["/tmp", "/var/tmp"];

/// The configured directories never swept, by their variables: D6's L1
/// tmpfs and CAS, the workspace root (its builds are `spawn scratch
/// sweep`'s, which knows their tasks), the release and backup directories,
/// and the fleet's or any standing PostgreSQL cluster.
const PROTECTED_VARS: [&str; 7] = [
    "SPAWN_D6_TMPFS_ROOT",
    "SPAWN_D6_CAS_DIR",
    "SPAWN_WORKSPACE_ROOT",
    "SPAWN_RSI_DIR",
    "SPAWN_BACKUP_DIR",
    "FLEET_PG",
    "PGDATA",
];

/// The host flags as given, within their bounds; nothing read yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gc) struct HostFlags {
    /// `--ram-root`: else [`DEFAULT_RAM_ROOT`] when it is in memory.
    pub(in crate::gc) ram_root: Option<PathBuf>,
    /// `--tmp-root`: else `TMPDIR` and [`SYSTEM_TMP`].
    pub(in crate::gc) tmp_root: Option<PathBuf>,
    /// `--worktree-root`: else no build directory is looked for.
    pub(in crate::gc) worktree_root: Option<PathBuf>,
    pub(in crate::gc) ttl: Ttls,
}

/// Where the RAM tier looks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum RamRoot {
    /// A canonical directory on tmpfs or ramfs.
    Swept(PathBuf),
    /// Nowhere, and why.
    Unavailable(RamAbsence),
}

/// Why the default RAM root is not swept. An explicit `--ram-root` that is
/// not in memory refuses the run instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum RamAbsence {
    /// No `/dev/shm` (macOS).
    Missing,
    /// `/dev/shm` is on a filesystem that is not in memory.
    NotRamBacked,
    /// No mount list says what `/dev/shm` is on.
    Unverifiable,
}

/// What a host sweep sweeps on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gc) struct HostPlan {
    pub(in crate::gc) ram: RamRoot,
    /// Canonical, each in a temporary directory.
    pub(in crate::gc) tmp_roots: Vec<PathBuf>,
    /// Canonical.
    pub(in crate::gc) worktree_root: Option<PathBuf>,
    pub(in crate::gc) ttl: Ttls,
    pub(in crate::gc) protected: Protected,
}

impl HostFlags {
    /// The plan these flags make on this host (its `mounts`), keeping the
    /// release directory `rsi_dir` and every configured Spawn directory.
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
            None => default_ram_root(mounts),
        };
        let tmp_roots = match &self.tmp_root {
            Some(dir) => vec![in_temp_dir(real_dir(dir, "--tmp-root")?)?],
            None => default_tmp_roots(),
        };
        let worktree_root = self
            .worktree_root
            .as_deref()
            .map(|dir| real_dir(dir, "--worktree-root"))
            .transpose()?;
        Ok(HostPlan {
            ram,
            tmp_roots,
            worktree_root,
            ttl: self.ttl,
            protected: protected(rsi_dir),
        })
    }
}

/// `dir` resolved, when it is a directory.
fn real_dir(dir: &Path, flag: &str) -> Result<PathBuf, String> {
    let root = fs::canonicalize(dir).map_err(|err| format!("{flag} {}: {err}", dir.display()))?;
    if !root.is_dir() {
        return Err(format!("{flag} {} is not a directory", dir.display()));
    }
    Ok(root)
}

/// [`DEFAULT_RAM_ROOT`], when it is there and in memory.
fn default_ram_root(mounts: &Mounts) -> RamRoot {
    let Ok(root) = fs::canonicalize(DEFAULT_RAM_ROOT) else {
        return RamRoot::Unavailable(RamAbsence::Missing);
    };
    match mounts.ram_backed(&root) {
        Some(true) if root.is_dir() => RamRoot::Swept(root),
        Some(_) => RamRoot::Unavailable(RamAbsence::NotRamBacked),
        None => RamRoot::Unavailable(RamAbsence::Unverifiable),
    }
}

/// `TMPDIR` and [`SYSTEM_TMP`], those that are directories, once each.
fn default_tmp_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = env_value("TMPDIR")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from(SYSTEM_TMP)])
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .filter(|dir| dir.is_dir())
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// `root` (canonical), when it is in a temporary directory.
fn in_temp_dir(root: PathBuf) -> Result<PathBuf, String> {
    let inside = TEMP_DIRS
        .iter()
        .map(PathBuf::from)
        .chain(env_value("TMPDIR").map(PathBuf::from))
        .chain([std::env::temp_dir()])
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .any(|dir| root.starts_with(dir));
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

/// `rsi_dir` and the directories [`PROTECTED_VARS`] name, resolved as far
/// as they exist.
fn protected(rsi_dir: &Path) -> Protected {
    let mut paths: Vec<PathBuf> = PROTECTED_VARS
        .iter()
        .filter_map(|name| env_value(name))
        .map(|value| PathBuf::from(value.trim()))
        .filter(|path| path.is_absolute())
        .chain([rsi_dir.to_path_buf()])
        .map(|path| spawn_host::canonical_root(&path))
        .collect();
    paths.sort();
    paths.dedup();
    Protected(paths)
}
