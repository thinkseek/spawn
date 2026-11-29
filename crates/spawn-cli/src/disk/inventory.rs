//! This host's disks ([`DiskInventory`]): the mount table's disks and its
//! usable tmpfs mounts, each filesystem once however often it is mounted,
//! with its figures, its role for the fleet ([`MountRole`]) and its media.

use std::path::{Path, PathBuf};

use super::GIB;
use super::mounts::{Kind, Mount, mount_of, parse_df_pk, parse_linux_mountinfo};
use super::space::{Figures, Statvfs, statvfs};

/// A disk at least this many times the root disk's capacity is a data disk
/// whatever its name, and roomier than the root disk when it has more room
/// available too.
pub(super) const DATA_CAPACITY_FACTOR: u64 = 2;

/// A tmpfs smaller than this holds no build (a container's 64 MiB
/// `/dev/shm`), so it is no room for the fleet.
const MEMORY_MIN_BYTES: u64 = GIB;

/// What a disk is to the fleet. It follows from the mount table and the
/// disks' capacities, never from free space, so a disk keeps its role from
/// one check to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MountRole {
    /// The filesystem that holds `/`.
    Root,
    /// Room for the fleet's heavy paths: `/data*`, `/mnt/*`, `/srv/*`, or a
    /// disk at least [`DATA_CAPACITY_FACTOR`] times the root disk.
    Data,
    /// A writable tmpfs of at least [`MEMORY_MIN_BYTES`]: RAM, the L0 tier.
    Memory,
    /// Any other disk (`/boot`, `/boot/efi`, a small separate partition).
    Other,
}

impl MountRole {
    /// The role's name in JSON and in a watched place's label.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Data => "data",
            Self::Memory => "memory",
            Self::Other => "other",
        }
    }
}

/// What the kernel says a disk is made of
/// (`/sys/dev/block/<major:minor>/queue/rotational`). A virtual disk may
/// say rotational whatever is under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskClass {
    /// `1`: a spinning disk.
    Rotational,
    /// `0`: flash.
    NonRotational,
    /// No hint: not Linux, or no block device of its own (a tmpfs, btrfs).
    Unknown,
}

impl DiskClass {
    /// The class `queue/rotational` holding `hint` names.
    pub(crate) fn of_hint(hint: &str) -> Self {
        match hint.trim() {
            "1" => Self::Rotational,
            "0" => Self::NonRotational,
            _ => Self::Unknown,
        }
    }

    /// The class's name in JSON.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Rotational => "rotational",
            Self::NonRotational => "non_rotational",
            Self::Unknown => "unknown",
        }
    }
}

/// One filesystem of this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Disk {
    pub(crate) device: String,
    /// Of its mounts, a writable one before a read-only one, then the
    /// shortest: `/` before a bind of it, `/System/Volumes/Data` before the
    /// sealed `/` of the same APFS container.
    pub(crate) mount_point: PathBuf,
    pub(crate) fs_type: Option<String>,
    pub(crate) read_only: bool,
    pub(crate) role: MountRole,
    pub(crate) media: DiskClass,
    pub(crate) figures: Figures,
    filesystem: String,
}

/// The mount table and the disks it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskInventory {
    /// Every mount, the skipped ones too: a path on `/proc`, on a
    /// container's overlay or on a small tmpfs is on no disk, not on `/`.
    mounts: Vec<Mount>,
    /// By mount point.
    pub(crate) disks: Vec<Disk>,
}

/// A mount of a disk or of usable memory, with its reading.
struct Measured {
    mount: Mount,
    kind: Kind,
    stat: Statvfs,
}

impl DiskInventory {
    /// The inventory of `mounts`: each disk and tmpfs measured by `measure`
    /// (`statvfs(2)` of its mount point; `None`, unreadable, leaves it
    /// out), told apart by `media`, and folded by filesystem. Of mounts
    /// stacked on one point only the topmost (the later) is there: a path
    /// reaches it, and `statvfs(2)` reads it, so a disk under it, or the
    /// initramfs `rootfs` under the real `/`, is no disk of this host.
    pub(crate) fn of(
        mounts: Vec<Mount>,
        measure: impl Fn(&Path) -> Option<Statvfs>,
        media: impl Fn(&Mount) -> DiskClass,
    ) -> Self {
        let visible: Vec<&Mount> = mounts
            .iter()
            .enumerate()
            .filter(|(at, mount)| {
                !mounts[at + 1..]
                    .iter()
                    .any(|later| later.point == mount.point)
            })
            .map(|(_, mount)| mount)
            .collect();
        let mut measured: Vec<Measured> = visible
            .iter()
            .copied()
            .filter_map(|mount| {
                let kind = mount.kind();
                if kind == Kind::Skipped {
                    return None;
                }
                let mut stat = measure(&mount.point)?;
                stat.read_only |= mount.read_only;
                let usable = kind == Kind::Disk
                    || (!stat.read_only && stat.figures.total_bytes >= MEMORY_MIN_BYTES);
                usable.then(|| Measured {
                    mount: mount.clone(),
                    kind,
                    stat,
                })
            })
            .collect();
        measured.sort_by(|a, b| {
            (a.stat.read_only, a.mount.point.components().count())
                .cmp(&(b.stat.read_only, b.mount.point.components().count()))
                .then_with(|| a.mount.point.cmp(&b.mount.point))
        });
        let holds_root = |filesystem: &str| {
            visible
                .iter()
                .any(|mount| mount.filesystem == filesystem && mount.point == Path::new("/"))
        };
        let mut disks: Vec<Disk> = Vec::new();
        for one in measured {
            if disks
                .iter()
                .any(|disk| disk.filesystem == one.mount.filesystem)
            {
                continue;
            }
            let role = match one.kind {
                Kind::Memory => MountRole::Memory,
                _ if holds_root(&one.mount.filesystem) => MountRole::Root,
                _ => MountRole::Other,
            };
            disks.push(Disk {
                media: media(&one.mount),
                device: one.mount.device,
                mount_point: one.mount.point,
                fs_type: one.mount.fs_type,
                read_only: one.stat.read_only,
                role,
                figures: one.stat.figures,
                filesystem: one.mount.filesystem,
            });
        }
        // A root disk that reads no capacity makes no disk big: twice
        // nothing is every disk, `/boot/efi` too.
        let root_total = disks
            .iter()
            .find(|disk| disk.role == MountRole::Root)
            .map(|root| root.figures.total_bytes)
            .filter(|&total| total > 0);
        for disk in &mut disks {
            let big = root_total.is_some_and(|total| {
                disk.figures.total_bytes >= total.saturating_mul(DATA_CAPACITY_FACTOR)
            });
            if disk.role == MountRole::Other && (data_path(&disk.mount_point) || big) {
                disk.role = MountRole::Data;
            }
        }
        disks.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        Self { mounts, disks }
    }

    /// The disk that holds `/`.
    pub(crate) fn root(&self) -> Option<&Disk> {
        self.disks.iter().find(|disk| disk.role == MountRole::Root)
    }

    /// The disk holding `path`, which must be canonical (symbolic links
    /// resolved: `spawn_host::canonical_root`): the disk of the mount it is
    /// on; `None` when that mount is no disk.
    pub(crate) fn disk_of(&self, path: &Path) -> Option<&Disk> {
        let mount = mount_of(&self.mounts, path)?;
        self.disks
            .iter()
            .find(|disk| disk.filesystem == mount.filesystem)
    }
}

/// `/data*`, `/mnt/*` and `/srv/*`: where hosts mount their data disks.
fn data_path(mount_point: &Path) -> bool {
    mount_point
        .iter()
        .nth(1)
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|first| first.starts_with("data") || first == "mnt" || first == "srv")
}

/// This host's inventory now: the mounts of `/proc/self/mountinfo`, else of
/// `df -Pkl` (macOS; `-l` keeps `df` off network mounts, which a dead
/// server hangs), each measured by `statvfs(2)`.
pub(crate) fn discover_disks() -> Result<DiskInventory, String> {
    let mounts = match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(text) => parse_linux_mountinfo(&text),
        Err(_) => parse_df_pk(&super::printed("df", &["-Pkl"])?),
    };
    Ok(DiskInventory::of(mounts, |path| statvfs(path).ok(), media))
}

/// The kernel's rotational hint for the block device under `mount`: its
/// own `queue/rotational`, or for a partition its disk's. Only a mountinfo
/// key (`major:minor`) names one.
fn media(mount: &Mount) -> DiskClass {
    let numbered = mount
        .filesystem
        .split_once(':')
        .is_some_and(|(major, minor)| {
            [major, minor]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        });
    if !numbered {
        return DiskClass::Unknown;
    }
    let device = Path::new("/sys/dev/block").join(&mount.filesystem);
    ["queue/rotational", "../queue/rotational"]
        .iter()
        .find_map(|hint| std::fs::read_to_string(device.join(hint)).ok())
        .map_or(DiskClass::Unknown, |hint| DiskClass::of_hint(&hint))
}
