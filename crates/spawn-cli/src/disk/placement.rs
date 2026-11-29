//! Where the fleet's heavy paths live, against this host's disks and RAM
//! ([`findings`]), and which disks the loop watches besides its configured
//! places ([`watched`]).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::inventory::{DATA_CAPACITY_FACTOR, Disk, DiskInventory, MountRole};
use super::place::{Place, tmpdir};
use super::ram::HostRam;
use super::{GIB, gib};
use crate::config::{env_value, home_dir};

/// A data disk with this much more room available than the root disk is
/// substantially roomier, whatever the two capacities ([`roomier`]).
const ROOMIER_BY: u64 = 100 * GIB;

/// The idle RAM from which RAM is worth holding the ephemeral paths
/// ([`PlacementFinding::IdleMemoryTier`]).
const IDLE_MEMORY_MIN: u64 = 64 * GIB;

/// A path the fleet fills, by what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Heavy {
    /// The workspace root: workspaces, mirrors, the transcript archive.
    Workspace,
    /// `TMPDIR` (else `/tmp`): the gate's scratch, with the data of its
    /// disposable test database server (scripts/rsi/gate-pg.sh).
    Tmpdir,
    /// `CARGO_HOME` (else `~/.cargo`, when there): the registry and git
    /// caches.
    CargoHome,
    /// `RUSTUP_HOME` (else `~/.rustup`, when there): the toolchains.
    RustupHome,
    /// `CARGO_TARGET_DIR`, when set: build output.
    CargoTargetDir,
    /// `PGDATA`, when set: a database cluster.
    Pgdata,
}

impl Heavy {
    /// Its name in JSON and in the log.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Tmpdir => "tmpdir",
            Self::CargoHome => "cargo_home",
            Self::RustupHome => "rustup_home",
            Self::CargoTargetDir => "cargo_target_dir",
            Self::Pgdata => "pgdata",
        }
    }

    /// Whether what it holds may be lost and made again (scratch, build
    /// output), so RAM may hold it.
    const fn ephemeral(self) -> bool {
        matches!(self, Self::Tmpdir | Self::CargoTargetDir)
    }
}

/// A heavy path, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeavyPath {
    pub(crate) heavy: Heavy,
    pub(crate) path: PathBuf,
}

/// The heavy paths of this process: the workspace root `root` and `TMPDIR`
/// as the loop watches them, Cargo's and rustup's homes (set, or present
/// under `HOME`), and `CARGO_TARGET_DIR` and `PGDATA` when set.
pub(crate) fn heavy_paths(root: Option<&Path>) -> Vec<HeavyPath> {
    let set = |name: &str| env_value(name).map(PathBuf::from);
    let home = |name: &str| {
        home_dir()
            .map(|home| home.join(name))
            .filter(|path| path.exists())
    };
    [
        (Heavy::Workspace, root.map(Path::to_path_buf)),
        (Heavy::Tmpdir, Some(tmpdir())),
        (
            Heavy::CargoHome,
            set("CARGO_HOME").or_else(|| home(".cargo")),
        ),
        (
            Heavy::RustupHome,
            set("RUSTUP_HOME").or_else(|| home(".rustup")),
        ),
        (Heavy::CargoTargetDir, set("CARGO_TARGET_DIR")),
        (Heavy::Pgdata, set("PGDATA")),
    ]
    .into_iter()
    .filter_map(|(heavy, path)| Some(HeavyPath { heavy, path: path? }))
    .collect()
}

/// A heavy path placed worse than this host allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlacementFinding {
    /// A heavy path on the root disk while a writable data disk is
    /// substantially roomier ([`roomier`]): it belongs on
    /// `recommended_mount`, the writable data disk with the most room.
    RootDiskMisuse {
        path_label: &'static str,
        configured_path: PathBuf,
        resolved_mount: PathBuf,
        root_avail_bytes: u64,
        recommended_mount: PathBuf,
        recommended_avail_bytes: u64,
    },
    /// An ephemeral path on a disk while at least [`IDLE_MEMORY_MIN`] of
    /// RAM sits idle ([`HostRam::ephemeral_budget`]): RAM could hold it.
    /// `recommended_mount` is the usable tmpfs with the most room, `None`
    /// when the host mounts none (a sized tmpfs is to be mounted).
    IdleMemoryTier {
        path_label: &'static str,
        configured_path: PathBuf,
        resolved_mount: PathBuf,
        ephemeral_ram_budget_bytes: u64,
        recommended_mount: Option<PathBuf>,
    },
}

impl PlacementFinding {
    /// Its name in JSON and in the log.
    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            Self::RootDiskMisuse { .. } => "root_disk_misuse",
            Self::IdleMemoryTier { .. } => "idle_memory_tier",
        }
    }

    /// Whether `other` is the same finding: the same kind about the same
    /// path, whatever its bytes now.
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.kind() == other.kind() && self.subject() == other.subject()
    }

    /// Its path: label and configured path.
    fn subject(&self) -> (&'static str, &Path) {
        match self {
            Self::RootDiskMisuse {
                path_label,
                configured_path,
                ..
            }
            | Self::IdleMemoryTier {
                path_label,
                configured_path,
                ..
            } => (*path_label, configured_path.as_path()),
        }
    }

    /// The sentence `spawn storage disks` and the loop's log say.
    pub(crate) fn line(&self) -> String {
        let (label, configured) = self.subject();
        match self {
            Self::RootDiskMisuse {
                resolved_mount,
                root_avail_bytes,
                recommended_mount,
                recommended_avail_bytes,
                ..
            } => format!(
                "{label} {} is on the root disk {} ({} free); {} has {} free",
                configured.display(),
                resolved_mount.display(),
                gib(*root_avail_bytes),
                recommended_mount.display(),
                gib(*recommended_avail_bytes),
            ),
            Self::IdleMemoryTier {
                resolved_mount,
                ephemeral_ram_budget_bytes,
                recommended_mount,
                ..
            } => format!(
                "{label} {} is on the disk {} while RAM could hold {} of ephemeral files; {}",
                configured.display(),
                resolved_mount.display(),
                gib(*ephemeral_ram_budget_bytes),
                recommended_mount.as_ref().map_or_else(
                    || "no tmpfs is mounted for them".to_string(),
                    |mount| format!("{} is a tmpfs", mount.display()),
                ),
            ),
        }
    }

    /// The sentence for this finding once it no longer holds.
    pub(crate) fn over(&self) -> String {
        let (label, configured) = self.subject();
        format!("{label} {}: {} is over", configured.display(), self.kind())
    }

    /// Its JSON: `finding`, its kind, and its fields.
    pub(crate) fn json(&self) -> Value {
        let shown = |path: &Path| path.display().to_string();
        let (label, configured) = self.subject();
        let mut value = json!({
            "finding": self.kind(),
            "path_label": label,
            "configured_path": shown(configured),
        });
        match self {
            Self::RootDiskMisuse {
                resolved_mount,
                root_avail_bytes,
                recommended_mount,
                recommended_avail_bytes,
                ..
            } => {
                value["resolved_mount"] = json!(shown(resolved_mount));
                value["root_avail_bytes"] = json!(root_avail_bytes);
                value["recommended_mount"] = json!(shown(recommended_mount));
                value["recommended_avail_bytes"] = json!(recommended_avail_bytes);
            }
            Self::IdleMemoryTier {
                resolved_mount,
                ephemeral_ram_budget_bytes,
                recommended_mount,
                ..
            } => {
                value["resolved_mount"] = json!(shown(resolved_mount));
                value["ephemeral_ram_budget_bytes"] = json!(ephemeral_ram_budget_bytes);
                value["recommended_mount"] = json!(recommended_mount.as_deref().map(shown));
            }
        }
        value
    }
}

/// Whether `disk` has substantially more room than the root disk `root`:
/// more available, and either [`DATA_CAPACITY_FACTOR`] times its capacity
/// (never of a root that reads no capacity: twice nothing is any disk) or
/// [`ROOMIER_BY`] more available.
fn roomier(disk: &Disk, root: &Disk) -> bool {
    let (avail, root_avail) = (disk.figures.avail_bytes, root.figures.avail_bytes);
    let root_total = root.figures.total_bytes;
    let bigger = root_total > 0
        && disk.figures.total_bytes >= root_total.saturating_mul(DATA_CAPACITY_FACTOR);
    avail > root_avail && (bigger || avail - root_avail >= ROOMIER_BY)
}

/// What is wrong with where `heavy` lives on `inventory`, given the host's
/// `ram`: a path on the root disk while a writable data disk is roomier,
/// an ephemeral path on a disk while RAM sits idle; one path may make both.
/// `canonical` resolves a path's symbolic links
/// (`spawn_host::canonical_root`; a test gives its paths resolved).
pub(crate) fn findings(
    inventory: &DiskInventory,
    ram: Option<&HostRam>,
    heavy: &[HeavyPath],
    canonical: impl Fn(&Path) -> PathBuf,
) -> Vec<PlacementFinding> {
    let writable = |role: MountRole| {
        inventory
            .disks
            .iter()
            .filter(move |disk| disk.role == role && !disk.read_only)
    };
    let roomiest = |role: MountRole| writable(role).max_by_key(|disk| disk.figures.avail_bytes);
    let root = inventory.root();
    let data = root
        .filter(|root| writable(MountRole::Data).any(|disk| roomier(disk, root)))
        .and_then(|_| roomiest(MountRole::Data));
    let budget = ram.map_or(0, HostRam::ephemeral_budget);
    let memory = roomiest(MountRole::Memory).map(|disk| disk.mount_point.clone());
    let mut found = Vec::new();
    for path in heavy {
        let Some(disk) = inventory.disk_of(&canonical(&path.path)) else {
            continue;
        };
        if let (Some(root), Some(data), MountRole::Root) = (root, data, disk.role) {
            found.push(PlacementFinding::RootDiskMisuse {
                path_label: path.heavy.label(),
                configured_path: path.path.clone(),
                resolved_mount: disk.mount_point.clone(),
                root_avail_bytes: root.figures.avail_bytes,
                recommended_mount: data.mount_point.clone(),
                recommended_avail_bytes: data.figures.avail_bytes,
            });
        }
        if path.heavy.ephemeral() && budget >= IDLE_MEMORY_MIN && disk.role != MountRole::Memory {
            found.push(PlacementFinding::IdleMemoryTier {
                path_label: path.heavy.label(),
                configured_path: path.path.clone(),
                resolved_mount: disk.mount_point.clone(),
                ephemeral_ram_budget_bytes: budget,
                recommended_mount: memory.clone(),
            });
        }
    }
    found
}

/// The places the loop watches besides `configured` (the workspace root
/// and `TMPDIR`): the root disk and every data disk, at its mount point
/// and labelled by its role, but for a disk that holds a configured place
/// (its room is read there, and a second reading would record it twice)
/// and a read-only disk: it takes none of the fleet's files, and full (an
/// ISO image, an archive) it would hold new executions for good.
/// `canonical` as for [`findings`].
pub(crate) fn watched(
    inventory: &DiskInventory,
    configured: &[Place],
    canonical: impl Fn(&Path) -> PathBuf,
) -> Vec<Place> {
    let held: Vec<&Path> = configured
        .iter()
        .filter_map(|place| inventory.disk_of(&canonical(&place.path)))
        .map(|disk| disk.mount_point.as_path())
        .collect();
    inventory
        .disks
        .iter()
        .filter(|disk| matches!(disk.role, MountRole::Root | MountRole::Data) && !disk.read_only)
        .filter(|disk| !held.contains(&disk.mount_point.as_path()))
        .map(|disk| Place {
            label: disk.role.label(),
            path: disk.mount_point.clone(),
        })
        .collect()
}
