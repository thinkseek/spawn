#![cfg(test)]
//! The disk module's tests. The mount tables, `statvfs(2)` readings and RAM
//! of real hosts (N252, N199, Mac24) are fixtures here, parsed as their
//! hosts print them: no test reads this host's disks but the `statvfs(2)`
//! ones of `room`.

use super::escalate::{escalations, gate_room_escalations};
use super::inventory::{DiskClass, DiskInventory, MountRole};
use super::mounts::{Kind, Mount, mount_of, parse_df_pk, parse_linux_mountinfo};
use super::place::{Measured, Place, Reading, places};
use super::placement::{Heavy, HeavyPath, PlacementFinding, findings, watched};
use super::ram::HostRam;
use super::report::{Tiers, USAGE, command, report_of, report_place};
use super::space::{Figures, Inodes, Space, Statvfs, free_bytes, space};
use super::thresholds::{Thresholds, recovery_margin_for};
use super::{GIB, MIB, Monitor, RECOVERY_MARGIN, gib, hold_new_executions};
use std::path::{Path, PathBuf};

mod escalate;
mod inventory;
mod monitor;
mod mounts;
mod placement;
mod room;
mod watch;

const THRESHOLDS: Thresholds = Thresholds {
    warn: 20 * GIB,
    floor: 2 * GIB,
};

fn place(path: &str) -> Place {
    Place {
        label: "workspace",
        path: PathBuf::from(path),
    }
}

fn reading(path: &str, free: u64) -> Reading {
    Reading {
        place: place(path),
        free,
    }
}

fn measured(label: &'static str, path: &str, free: u64, total: u64) -> Measured {
    Measured {
        reading: Reading {
            place: Place {
                label,
                path: PathBuf::from(path),
            },
            free,
        },
        total: Some(total),
    }
}

/// A writable filesystem's `statvfs(2)` reading of these bytes, with no
/// inode count.
fn stat(total_bytes: u64, used_bytes: u64, avail_bytes: u64) -> Statvfs {
    Statvfs {
        figures: Figures {
            total_bytes,
            used_bytes,
            avail_bytes,
            inodes: None,
        },
        read_only: false,
    }
}

/// A fixture's path as it is: its symbolic links are resolved already.
fn as_given(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn heavy(kind: Heavy, path: &str) -> HeavyPath {
    HeavyPath {
        heavy: kind,
        path: PathBuf::from(path),
    }
}

/// What the placement says of N252's `TMPDIR` on its root disk.
const N252_TMPDIR_MISUSE: &str =
    "tmpdir /tmp is on the root disk / (55.0 GiB free); /data01 has 3174.0 GiB free";

/// N252's `/proc/self/mountinfo`, its options trimmed: `/` on an ext4, two
/// xfs data disks, `/var/lib/docker` a bind of `/data00/docker` with a
/// container's overlay under it, the EFI partition, a snap, `/dev/shm`, and
/// the kernel's and the system's own mounts.
const N252_MOUNTINFO: &str = "\
24 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro
25 24 0:6 / /dev rw,nosuid,relatime shared:2 - devtmpfs udev rw,mode=755
26 25 0:23 / /dev/pts rw,nosuid,noexec,relatime shared:3 - devpts devpts rw,gid=5,mode=620
27 25 0:24 / /dev/shm rw,nosuid,nodev shared:4 - tmpfs tmpfs rw
28 24 0:25 / /run rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,mode=755
29 24 0:22 / /sys rw,nosuid,nodev,noexec,relatime shared:7 - sysfs sysfs rw
30 29 0:26 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:9 - cgroup2 cgroup2 rw
31 24 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
32 24 259:1 / /boot/efi rw,relatime shared:22 - vfat /dev/nvme0n1p1 rw,fmask=0077
33 24 7:0 / /snap/core20/2318 ro,nodev,relatime shared:23 - squashfs /dev/loop0 ro
40 24 259:5 / /data00 rw,relatime shared:20 - xfs /dev/nvme1n1 rw,attr2,inode64
41 24 259:6 / /data01 rw,relatime shared:21 - xfs /dev/nvme2n1 rw,attr2,inode64
44 28 0:45 / /run/user/1000 rw,nosuid,nodev,relatime shared:30 - tmpfs tmpfs rw,mode=700
45 24 259:5 /docker /var/lib/docker rw,relatime shared:20 - xfs /dev/nvme1n1 rw,attr2
46 45 0:50 / /var/lib/docker/overlay2/4f1c/merged rw,relatime - overlay overlay rw
";

/// What `statvfs(2)` says on N252: `/` 99 GiB with 40 GiB used and 55 GiB
/// free, `/data00` 3.5 TiB with 1.6 TiB free, `/data01` 3.5 TiB with
/// 3.1 TiB free, a 125 GiB `/dev/shm`.
fn n252_measure(path: &Path) -> Option<Statvfs> {
    let (total, used, avail) = match path.to_str()? {
        "/" => (99 * GIB, 40 * GIB, 55 * GIB),
        "/boot/efi" => (512 * MIB, 6 * MIB, 506 * MIB),
        "/data00" | "/var/lib/docker" => (3584 * GIB, 1946 * GIB, 1638 * GIB),
        "/data01" => (3584 * GIB, 410 * GIB, 3174 * GIB),
        "/dev/shm" => (125 * GIB, 0, 125 * GIB),
        _ => return None,
    };
    Some(stat(total, used, avail))
}

/// N252's inventory with `edit` made to its mount table first.
fn n252_with(edit: impl FnOnce(&mut Vec<Mount>)) -> DiskInventory {
    let mut mounts = parse_linux_mountinfo(N252_MOUNTINFO);
    edit(&mut mounts);
    DiskInventory::of(mounts, n252_measure, |_| DiskClass::Unknown)
}

fn n252() -> DiskInventory {
    n252_with(|_| {})
}

/// Mac24's `df -Pki`, its columns closed up: the sealed system snapshot at
/// `/` and the data volume of one APFS container, 460 GiB with 7.2 GiB
/// free, the volumes macOS keeps for itself, devfs and the automounter.
const MAC24_DF: &str = "\
Filesystem 1024-blocks Used Available Capacity iused ifree %iused Mounted on
/dev/disk3s1s1 482797652 17589736 7549747 70% 453019 75497470 1% /
devfs 201 201 0 100% 698 0 100% /dev
/dev/disk3s6 482797652 2097172 7549747 22% 2 75497470 0% /System/Volumes/VM
/dev/disk3s2 482797652 15192572 7549747 67% 1535 75497470 0% /System/Volumes/Preboot
/dev/disk3s4 482797652 984948 7549747 12% 478 75497470 0% /System/Volumes/Update
/dev/disk1s2 512000 6164 492780 2% 1 4927800 0% /System/Volumes/xarts
/dev/disk1s1 512000 6144 492780 2% 36 4927800 0% /System/Volumes/iSCPreboot
/dev/disk1s3 512000 2052 492780 1% 103 4927800 0% /System/Volumes/Hardware
/dev/disk3s5 482797652 457000000 7549747 99% 3890744 75497470 5% /System/Volumes/Data
map auto_home 0 0 0 100% 0 0 - /System/Volumes/Data/home
/dev/disk2s1 5242836 2311388 2910428 45% 69 29104280 0% /System/Volumes/Update/SFR/mnt1
/dev/disk3s1 482797652 17589736 7549747 70% 458731 75497470 1% /System/Volumes/Update/mnt1
";

/// What `statvfs(2)` says on Mac24 of the two mounts the inventory reads:
/// the read-only sealed `/` and the data volume, at 99%.
fn mac24_measure(path: &Path) -> Option<Statvfs> {
    let kib = |count: u64| count * 1024;
    match path.to_str()? {
        "/" => Some(Statvfs {
            read_only: true,
            ..stat(kib(482_797_652), kib(17_589_736), kib(7_549_747))
        }),
        "/System/Volumes/Data" => Some(stat(kib(482_797_652), kib(457_000_000), kib(7_549_747))),
        _ => None,
    }
}

fn mac24() -> DiskInventory {
    DiskInventory::of(parse_df_pk(MAC24_DF), mac24_measure, |_| DiskClass::Unknown)
}

/// N199's `/proc/meminfo`: 495 GiB of RAM, 488 GiB available.
const N199_MEMINFO: &str = "\
MemTotal:       519045120 kB
MemFree:        498073600 kB
MemAvailable:   511705088 kB
Buffers:          1048576 kB
Cached:           6291456 kB
SwapTotal:        8388604 kB
SwapFree:         8388604 kB
";

/// Mac24's `sysctl -n hw.memsize`: 24 GiB.
const MAC24_MEMSIZE: &str = "25769803776\n";

/// Mac24's `vm_stat`, as it printed it on 2026-11-29.
const MAC24_VM_STAT: &str = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                4914.
Pages active:                            513013.
Pages inactive:                          511217.
Pages speculative:                          934.
Pages throttled:                              0.
Pages wired down:                        172350.
Pages purgeable:                           2668.
\"Translation faults\":               20813052446.
Pages copy-on-write:                  332482770.
File-backed pages:                       226892.
Anonymous pages:                         798272.
Pages stored in compressor:              807542.
Pages occupied by compressor:            331344.
";
