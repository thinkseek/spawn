//! Storage probes: `statvfs(2)`, thresholds, host RAM, mount-table parsing, disk inventory, places, and placement.

use std::path::{Path, PathBuf};

use rustix::fs::StatVfsMountFlags;
use serde_json::{Value, json};

use super::{GIB, MIB, RECOVERY_MARGIN, gib, printed};
use crate::config::{env_value, home_dir};

const MIN_WARN_BYTES: u64 = 64 * MIB;
const MIN_FLOOR_BYTES: u64 = 16 * MIB;
const RESERVE_MIN_BYTES: u64 = 32 * GIB;
const DATA_CAPACITY_FACTOR: u64 = 2;
const MEMORY_MIN_BYTES: u64 = GIB;
const ROOMIER_BY: u64 = 100 * GIB;
const IDLE_MEMORY_MIN: u64 = 64 * GIB;

const PSEUDO: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rootfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "squashfs",
    "sysfs",
    "tracefs",
];
const REMOTE: &[&str] = &[
    "9p",
    "afs",
    "ceph",
    "cifs",
    "glusterfs",
    "nfs",
    "nfs4",
    "smb3",
    "smbfs",
    "sshfs",
    "virtiofs",
];
const SYSTEM_TREES: &[&str] = &["/run", "/sys", "/proc", "/dev"];

// --- statvfs(2) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Space {
    pub(crate) free: u64,
    pub(crate) total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Inodes {
    pub(crate) total: u64,
    pub(crate) free: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Figures {
    pub(crate) total_bytes: u64,
    pub(crate) used_bytes: u64,
    pub(crate) avail_bytes: u64,
    pub(crate) inodes: Option<Inodes>,
}

impl Figures {
    pub(crate) fn used_pct(&self) -> u64 {
        let used = u128::from(self.used_bytes);
        let room = used + u128::from(self.avail_bytes);
        if room == 0 {
            0
        } else {
            u64::try_from((used * 100).div_ceil(room)).unwrap_or(100)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Statvfs {
    pub(crate) figures: Figures,
    pub(crate) read_only: bool,
}

pub(crate) fn statvfs(path: &Path) -> Result<Statvfs, String> {
    let st = rustix::fs::statvfs(path).map_err(|e| format!("statvfs {}: {e}", path.display()))?;
    let unit = if st.f_frsize > 0 {
        st.f_frsize
    } else {
        st.f_bsize
    };
    let total_bytes = st.f_blocks.saturating_mul(unit);
    Ok(Statvfs {
        figures: Figures {
            total_bytes,
            used_bytes: total_bytes.saturating_sub(st.f_bfree.saturating_mul(unit)),
            avail_bytes: st.f_bavail.saturating_mul(unit),
            inodes: (st.f_files > 0).then_some(Inodes {
                total: st.f_files,
                free: st.f_ffree,
            }),
        },
        read_only: st.f_flag.contains(StatVfsMountFlags::RDONLY),
    })
}

pub(crate) fn space(path: &Path) -> Result<Space, String> {
    statvfs(path).map(|s| Space {
        free: s.figures.avail_bytes,
        total: s.figures.total_bytes,
    })
}

pub(crate) fn free_bytes(path: &Path) -> Result<u64, String> {
    space(path).map(|m| m.free)
}

// --- Thresholds ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Thresholds {
    pub(crate) warn: u64,
    pub(crate) floor: u64,
}

fn cap_to_volume(cfg: u64, total: u64, ratio_div: u64, min_b: u64, max_share_div: u64) -> u64 {
    if cfg == 0 || total == 0 {
        return cfg;
    }
    cfg.min((total / ratio_div).max(min_b.min((total / max_share_div).max(1))))
}

impl Thresholds {
    pub(crate) fn from_env() -> Self {
        let g = |name: &str, def: u64| {
            env_value(name)
                .and_then(|t| t.trim().parse::<u64>().ok())
                .unwrap_or(def)
                .saturating_mul(GIB)
        };
        Self {
            warn: g("SPAWN_DISK_WARN_GB", 20),
            floor: g("SPAWN_DISK_FLOOR_GB", 2),
        }
    }

    pub(crate) fn effective_for(self, total_bytes: Option<u64>) -> Self {
        let Some(total) = total_bytes.filter(|&b| b > 0) else {
            return self;
        };
        Self {
            warn: cap_to_volume(self.warn, total, 5, MIN_WARN_BYTES, 2),
            floor: cap_to_volume(self.floor, total, 10, MIN_FLOOR_BYTES, 4),
        }
    }
}

pub(crate) fn recovery_margin_for(total_bytes: Option<u64>) -> u64 {
    total_bytes
        .filter(|&b| b > 0)
        .map_or(RECOVERY_MARGIN, |t| (t / 20).clamp(1, RECOVERY_MARGIN))
}

// --- Host RAM (L0 tier) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Swap {
    pub(crate) total_bytes: u64,
    pub(crate) free_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostRam {
    pub(crate) total_bytes: u64,
    pub(crate) avail_bytes: u64,
    pub(crate) swap: Option<Swap>,
}

impl HostRam {
    pub(crate) fn ephemeral_budget(&self) -> u64 {
        self.avail_bytes
            .saturating_sub(RESERVE_MIN_BYTES.max(self.total_bytes / 4))
    }

    pub(crate) fn from_meminfo(text: &str) -> Option<Self> {
        Some(Self {
            total_bytes: meminfo_bytes(text, "MemTotal")?,
            avail_bytes: meminfo_bytes(text, "MemAvailable")?,
            swap: meminfo_bytes(text, "SwapTotal")
                .zip(meminfo_bytes(text, "SwapFree"))
                .map(|(total_bytes, free_bytes)| Swap {
                    total_bytes,
                    free_bytes,
                }),
        })
    }

    pub(crate) fn from_vm_stat(memsize: &str, vm_stat: &str) -> Option<Self> {
        let page: u64 = vm_stat
            .split_once("page size of ")?
            .1
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        let pages = |name: &str| {
            vm_stat.lines().find_map(|l| {
                l.strip_prefix(name)?
                    .strip_prefix(':')?
                    .trim()
                    .trim_end_matches('.')
                    .parse::<u64>()
                    .ok()
            })
        };
        let avail_pages = ["Pages free", "Pages inactive", "Pages speculative"]
            .into_iter()
            .try_fold(0_u64, |sum, n| Some(sum.saturating_add(pages(n)?)))?;
        Some(Self {
            total_bytes: memsize.trim().parse().ok()?,
            avail_bytes: avail_pages.saturating_mul(page),
            swap: None,
        })
    }
}

pub(crate) fn meminfo_bytes(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut w = l.strip_prefix(name)?.strip_prefix(':')?.split_whitespace();
        let kib: u64 = w.next()?.parse().ok()?;
        (w.next()? == "kB").then(|| kib.saturating_mul(1024))
    })
}

pub(crate) fn host_ram() -> Option<HostRam> {
    match std::fs::read_to_string("/proc/meminfo") {
        Ok(text) => HostRam::from_meminfo(&text),
        Err(_) => HostRam::from_vm_stat(
            &printed("sysctl", &["-n", "hw.memsize"]).ok()?,
            &printed("vm_stat", &[]).ok()?,
        ),
    }
}

// --- Mount table ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mount {
    pub(crate) device: String,
    pub(crate) point: PathBuf,
    pub(crate) fs_type: Option<String>,
    pub(crate) read_only: bool,
    pub(crate) filesystem: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Disk,
    Memory,
    Skipped,
}

impl Mount {
    pub(crate) fn kind(&self) -> Kind {
        let fs = self.fs_type.as_deref();
        let os_vol = self.point.starts_with("/System/Volumes")
            && self.point != Path::new("/System/Volumes/Data");
        let no_disk = fs
            .is_some_and(|f| f.starts_with("fuse.") || PSEUDO.contains(&f) || REMOTE.contains(&f));
        if os_vol || no_disk {
            Kind::Skipped
        } else if fs == Some("tmpfs") {
            let sys = self.point != Path::new("/dev/shm")
                && SYSTEM_TREES.iter().any(|t| self.point.starts_with(t));
            if sys { Kind::Skipped } else { Kind::Memory }
        } else if fs.is_some() || self.device.starts_with("/dev/") {
            Kind::Disk
        } else {
            Kind::Skipped
        }
    }
}

pub(crate) fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.point))
        .max_by_key(|m| m.point.components().count())
}

pub(crate) fn parse_linux_mountinfo(text: &str) -> Vec<Mount> {
    text.lines().filter_map(mountinfo_line).collect()
}

fn mountinfo_line(line: &str) -> Option<Mount> {
    let (head, tail) = line.split_once(" - ")?;
    let f: Vec<&str> = head.split(' ').collect();
    let [_, _, dev_id, _, point, opts, ..] = f.as_slice() else {
        return None;
    };
    let mut t = tail.split(' ');
    let fs_type = t.next().filter(|w| !w.is_empty())?;
    let source = t.next()?;
    let super_opts = t.next().unwrap_or_default();
    let read_only = [*opts, super_opts]
        .iter()
        .any(|l| l.split(',').any(|o| o == "ro"));
    Some(Mount {
        device: unescape_octal(source),
        point: PathBuf::from(unescape_octal(point)),
        fs_type: Some(unescape_octal(fs_type)),
        read_only,
        filesystem: (*dev_id).to_string(),
    })
}

fn unescape_octal(field: &str) -> String {
    let (bytes, mut out, mut at) = (field.as_bytes(), Vec::with_capacity(field.len()), 0);
    while at < bytes.len() {
        let esc = bytes
            .get(at + 1..at + 4)
            .filter(|_| bytes[at] == b'\\')
            .and_then(|d| {
                d.iter().try_fold(0_u32, |v, c| {
                    (b'0'..=b'7')
                        .contains(c)
                        .then(|| v * 8 + u32::from(c - b'0'))
                })
            })
            .and_then(|v| u8::try_from(v).ok());
        if let Some(b) = esc {
            out.push(b);
            at += 4;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_df_pk(text: &str) -> Vec<Mount> {
    text.lines().filter_map(df_line).collect()
}

fn df_line(line: &str) -> Option<Mount> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let is_size = |w: &[&str]| {
        matches!(w, [a, b, c, p, ..]
            if [a, b, c].iter().all(|x| x.parse::<u64>().is_ok()) && p.ends_with('%'))
    };
    let is_inode = |w: &[&str]| {
        matches!(w, [a, b, p, ..]
            if [a, b].iter().all(|x| x.parse::<u64>().is_ok()) && (p.ends_with('%') || *p == "-"))
    };
    let at = (1..words.len()).find(|&i| is_size(&words[i..]))?;
    let cols = if is_inode(&words[at + 4..]) { 7 } else { 4 };
    let point = words.get(at + cols..).filter(|r| !r.is_empty())?.join(" ");
    let device = words[..at].join(" ");
    let filesystem = device
        .strip_prefix("/dev/disk")
        .and_then(|r| {
            let n = r.find(|c: char| !c.is_ascii_digit())?;
            (n > 0 && r[n..].starts_with('s')).then(|| format!("/dev/disk{}", &r[..n]))
        })
        .unwrap_or_else(|| device.clone());
    Some(Mount {
        device,
        point: PathBuf::from(point),
        fs_type: None,
        read_only: false,
        filesystem,
    })
}

// --- Disk inventory ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MountRole {
    Root,
    Data,
    Memory,
    Other,
}

impl MountRole {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Data => "data",
            Self::Memory => "memory",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskClass {
    Rotational,
    NonRotational,
    Unknown,
}

impl DiskClass {
    pub(crate) fn of_hint(hint: &str) -> Self {
        match hint.trim() {
            "1" => Self::Rotational,
            "0" => Self::NonRotational,
            _ => Self::Unknown,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Rotational => "rotational",
            Self::NonRotational => "non_rotational",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Disk {
    pub(crate) device: String,
    pub(crate) mount_point: PathBuf,
    pub(crate) fs_type: Option<String>,
    pub(crate) read_only: bool,
    pub(crate) role: MountRole,
    pub(crate) media: DiskClass,
    pub(crate) figures: Figures,
    filesystem: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskInventory {
    mounts: Vec<Mount>,
    pub(crate) disks: Vec<Disk>,
}

impl DiskInventory {
    pub(crate) fn of(
        mounts: Vec<Mount>,
        measure: impl Fn(&Path) -> Option<Statvfs>,
        media: impl Fn(&Mount) -> DiskClass,
    ) -> Self {
        let visible: Vec<&Mount> = mounts
            .iter()
            .enumerate()
            .filter(|(i, m)| !mounts[i + 1..].iter().any(|l| l.point == m.point))
            .map(|(_, m)| m)
            .collect();
        let mut measured: Vec<(Mount, Kind, Statvfs)> = visible
            .iter()
            .copied()
            .filter_map(|m| {
                let kind = m.kind();
                if kind == Kind::Skipped {
                    return None;
                }
                let mut st = measure(&m.point)?;
                st.read_only |= m.read_only;
                (kind == Kind::Disk
                    || (!st.read_only && st.figures.total_bytes >= MEMORY_MIN_BYTES))
                    .then(|| (m.clone(), kind, st))
            })
            .collect();
        measured.sort_by(|a, b| {
            (a.2.read_only, a.0.point.components().count())
                .cmp(&(b.2.read_only, b.0.point.components().count()))
                .then_with(|| a.0.point.cmp(&b.0.point))
        });
        let holds_root = |fs: &str| {
            visible
                .iter()
                .any(|m| m.filesystem == fs && m.point == Path::new("/"))
        };
        let mut disks: Vec<Disk> = Vec::new();
        for (m, kind, st) in measured {
            if disks.iter().any(|d| d.filesystem == m.filesystem) {
                continue;
            }
            let role = match kind {
                Kind::Memory => MountRole::Memory,
                _ if holds_root(&m.filesystem) => MountRole::Root,
                _ => MountRole::Other,
            };
            disks.push(Disk {
                media: media(&m),
                device: m.device,
                mount_point: m.point,
                fs_type: m.fs_type,
                read_only: st.read_only,
                role,
                figures: st.figures,
                filesystem: m.filesystem,
            });
        }
        let root_total = disks
            .iter()
            .find(|d| d.role == MountRole::Root)
            .map(|r| r.figures.total_bytes)
            .filter(|&t| t > 0);
        for d in &mut disks {
            let big = root_total
                .is_some_and(|t| d.figures.total_bytes >= t.saturating_mul(DATA_CAPACITY_FACTOR));
            let data_pt = d
                .mount_point
                .iter()
                .nth(1)
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|f| f.starts_with("data") || f == "mnt" || f == "srv");
            if d.role == MountRole::Other && (data_pt || big) {
                d.role = MountRole::Data;
            }
        }
        disks.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        Self { mounts, disks }
    }

    pub(crate) fn root(&self) -> Option<&Disk> {
        self.disks.iter().find(|d| d.role == MountRole::Root)
    }

    pub(crate) fn disk_of(&self, path: &Path) -> Option<&Disk> {
        let mount = mount_of(&self.mounts, path)?;
        self.disks.iter().find(|d| d.filesystem == mount.filesystem)
    }
}

pub(crate) fn discover_disks() -> Result<DiskInventory, String> {
    let mounts = match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(text) => parse_linux_mountinfo(&text),
        Err(_) => parse_df_pk(&printed("df", &["-Pkl"])?),
    };
    Ok(DiskInventory::of(mounts, |p| statvfs(p).ok(), media_of))
}

fn media_of(mount: &Mount) -> DiskClass {
    let numbered = mount.filesystem.split_once(':').is_some_and(|(a, b)| {
        [a, b]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
    });
    if !numbered {
        return DiskClass::Unknown;
    }
    let dev = Path::new("/sys/dev/block").join(&mount.filesystem);
    ["queue/rotational", "../queue/rotational"]
        .iter()
        .find_map(|h| std::fs::read_to_string(dev.join(h)).ok())
        .map_or(DiskClass::Unknown, |h| DiskClass::of_hint(&h))
}

// --- Places & readings ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) label: &'static str,
    pub(crate) path: PathBuf,
}

fn tmpdir() -> PathBuf {
    env_value("TMPDIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

pub(crate) fn places(root: Option<&Path>) -> Vec<Place> {
    let mut out: Vec<Place> = root
        .map(|r| Place {
            label: "workspace",
            path: r.to_path_buf(),
        })
        .into_iter()
        .collect();
    out.push(Place {
        label: "tmpdir",
        path: tmpdir(),
    });
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reading {
    pub(crate) place: Place,
    pub(crate) free: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Measured {
    pub(super) reading: Reading,
    pub(super) total: Option<u64>,
}

pub(super) fn read_measured(places: &[Place]) -> (Vec<Measured>, Vec<String>) {
    let (mut readings, mut errors) = (Vec::new(), Vec::new());
    for place in places {
        match space(&place.path) {
            Ok(m) => readings.push(Measured {
                reading: Reading {
                    place: place.clone(),
                    free: m.free,
                },
                total: Some(m.total),
            }),
            Err(e) => errors.push(format!("disk: {e}")),
        }
    }
    (readings, errors)
}

pub(super) fn crossing(
    was_low: bool,
    reading: &Reading,
    total: Option<u64>,
    thresholds: Thresholds,
) -> Option<Value> {
    let eff = thresholds.effective_for(total);
    let state = if !was_low && reading.free < eff.warn {
        "low"
    } else if was_low && reading.free >= eff.warn.saturating_add(recovery_margin_for(total)) {
        "recovered"
    } else {
        return None;
    };
    let mut rec = json!({
        "type": "host.disk", "label": reading.place.label,
        "path": reading.place.path.display().to_string(), "state": state,
        "free_bytes": reading.free, "warn_bytes": eff.warn, "floor_bytes": eff.floor,
    });
    if let Some(t) = total {
        rec["total_bytes"] = json!(t);
    }
    Some(rec)
}

// --- Heavy-path placement ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Heavy {
    Workspace,
    Tmpdir,
    CargoHome,
    RustupHome,
    CargoTargetDir,
    Pgdata,
}

impl Heavy {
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

    const fn ephemeral(self) -> bool {
        matches!(self, Self::Tmpdir | Self::CargoTargetDir)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeavyPath {
    pub(crate) heavy: Heavy,
    pub(crate) path: PathBuf,
}

pub(crate) fn heavy_paths(root: Option<&Path>) -> Vec<HeavyPath> {
    let set = |n: &str| env_value(n).map(PathBuf::from);
    let home = |n: &str| home_dir().map(|h| h.join(n)).filter(|p| p.exists());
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlacementFinding {
    RootDiskMisuse {
        path_label: &'static str,
        configured_path: PathBuf,
        resolved_mount: PathBuf,
        root_avail_bytes: u64,
        recommended_mount: PathBuf,
        recommended_avail_bytes: u64,
    },
    IdleMemoryTier {
        path_label: &'static str,
        configured_path: PathBuf,
        resolved_mount: PathBuf,
        ephemeral_ram_budget_bytes: u64,
        recommended_mount: Option<PathBuf>,
    },
}

impl PlacementFinding {
    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            Self::RootDiskMisuse { .. } => "root_disk_misuse",
            Self::IdleMemoryTier { .. } => "idle_memory_tier",
        }
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.kind() == other.kind() && self.subject() == other.subject()
    }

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

    pub(crate) fn line(&self) -> String {
        let (label, cfg) = self.subject();
        match self {
            Self::RootDiskMisuse {
                resolved_mount,
                root_avail_bytes,
                recommended_mount,
                recommended_avail_bytes,
                ..
            } => format!(
                "{label} {} is on the root disk {} ({} free); {} has {} free",
                cfg.display(),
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
                cfg.display(),
                resolved_mount.display(),
                gib(*ephemeral_ram_budget_bytes),
                recommended_mount.as_ref().map_or_else(
                    || "no tmpfs is mounted for them".to_string(),
                    |m| format!("{} is a tmpfs", m.display()),
                ),
            ),
        }
    }

    pub(crate) fn over(&self) -> String {
        let (label, cfg) = self.subject();
        format!("{label} {}: {} is over", cfg.display(), self.kind())
    }

    pub(crate) fn json(&self) -> Value {
        let shown = |p: &Path| p.display().to_string();
        let (label, cfg) = self.subject();
        match self {
            Self::RootDiskMisuse {
                resolved_mount,
                root_avail_bytes,
                recommended_mount,
                recommended_avail_bytes,
                ..
            } => json!({
                "finding": self.kind(), "path_label": label, "configured_path": shown(cfg),
                "resolved_mount": shown(resolved_mount), "root_avail_bytes": root_avail_bytes,
                "recommended_mount": shown(recommended_mount),
                "recommended_avail_bytes": recommended_avail_bytes,
            }),
            Self::IdleMemoryTier {
                resolved_mount,
                ephemeral_ram_budget_bytes,
                recommended_mount,
                ..
            } => json!({
                "finding": self.kind(), "path_label": label, "configured_path": shown(cfg),
                "resolved_mount": shown(resolved_mount),
                "ephemeral_ram_budget_bytes": ephemeral_ram_budget_bytes,
                "recommended_mount": recommended_mount.as_deref().map(shown),
            }),
        }
    }
}

fn roomier(disk: &Disk, root: &Disk) -> bool {
    let (avail, root_avail, root_total) = (
        disk.figures.avail_bytes,
        root.figures.avail_bytes,
        root.figures.total_bytes,
    );
    let bigger = root_total > 0
        && disk.figures.total_bytes >= root_total.saturating_mul(DATA_CAPACITY_FACTOR);
    avail > root_avail && (bigger || avail - root_avail >= ROOMIER_BY)
}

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
            .filter(move |d| d.role == role && !d.read_only)
    };
    let roomiest = |role: MountRole| writable(role).max_by_key(|d| d.figures.avail_bytes);
    let root = inventory.root();
    let data = root
        .filter(|r| writable(MountRole::Data).any(|d| roomier(d, r)))
        .and_then(|_| roomiest(MountRole::Data));
    let budget = ram.map_or(0, HostRam::ephemeral_budget);
    let memory = roomiest(MountRole::Memory).map(|d| d.mount_point.clone());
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

pub(crate) fn watched(
    inventory: &DiskInventory,
    configured: &[Place],
    canonical: impl Fn(&Path) -> PathBuf,
) -> Vec<Place> {
    let held: Vec<&Path> = configured
        .iter()
        .filter_map(|p| inventory.disk_of(&canonical(&p.path)))
        .map(|d| d.mount_point.as_path())
        .collect();
    inventory
        .disks
        .iter()
        .filter(|d| matches!(d.role, MountRole::Root | MountRole::Data) && !d.read_only)
        .filter(|d| !held.contains(&d.mount_point.as_path()))
        .map(|d| Place {
            label: d.role.label(),
            path: d.mount_point.clone(),
        })
        .collect()
}
