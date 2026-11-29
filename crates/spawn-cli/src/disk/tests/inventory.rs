#![cfg(test)]
//! The inventory: each filesystem once, pseudo, system and container mounts
//! left out, and each disk's role, on N252's and Mac24's mount tables.

use super::{
    DiskClass, DiskInventory, Figures, GIB, Heavy, MIB, MountRole, N252_MOUNTINFO,
    PlacementFinding, as_given, findings, heavy, mac24, mac24_measure, n252, n252_measure,
    parse_df_pk, parse_linux_mountinfo, stat, watched,
};
use std::path::Path;

fn summary(inventory: &DiskInventory) -> Vec<(String, MountRole, bool)> {
    inventory
        .disks
        .iter()
        .map(|disk| {
            let point = disk.mount_point.display().to_string();
            (point, disk.role, disk.read_only)
        })
        .collect()
}

fn on(inventory: &DiskInventory, path: &str) -> Option<String> {
    inventory
        .disk_of(Path::new(path))
        .map(|disk| disk.mount_point.display().to_string())
}

#[test]
fn n252_has_its_root_two_data_disks_its_shm_and_its_efi_partition_once_each() {
    let inventory = n252();
    assert_eq!(
        summary(&inventory),
        [
            ("/".to_string(), MountRole::Root, false),
            ("/boot/efi".to_string(), MountRole::Other, false),
            ("/data00".to_string(), MountRole::Data, false),
            ("/data01".to_string(), MountRole::Data, false),
            ("/dev/shm".to_string(), MountRole::Memory, false),
        ],
        "/var/lib/docker is /data00 bound; proc, sysfs, cgroup2, devpts, devtmpfs, a snap, \
         an overlay and the tmpfs mounts under /run are no disk"
    );
    let data00 = &inventory.disks[2];
    assert_eq!(data00.device, "/dev/nvme1n1");
    assert_eq!(data00.fs_type.as_deref(), Some("xfs"));
    assert_eq!(data00.figures.avail_bytes, 1638 * GIB);
    assert_eq!(
        inventory.root().map(|root| root.figures.total_bytes),
        Some(99 * GIB)
    );
    assert_eq!(
        on(&inventory, "/var/lib/docker/x").as_deref(),
        Some("/data00")
    );
    assert_eq!(on(&inventory, "/tmp/spawn-gate.x").as_deref(), Some("/"));
    for nowhere in [
        "/proc/self",
        "/run/user/1000/x",
        "/var/lib/docker/overlay2/4f1c/merged/x",
    ] {
        assert_eq!(on(&inventory, nowhere), None, "{nowhere} is on no disk");
    }
}

/// A bind mount is the disk it binds; of its mounts, a writable one names
/// it, then the shortest; and a bind of a directory of `/` is the root disk,
/// never a data disk of its own, whatever its name.
#[test]
fn bind_mounts_fold_into_their_disk_and_a_bind_of_a_root_directory_is_the_root_disk() {
    let mut mounts = parse_linux_mountinfo(N252_MOUNTINFO);
    mounts.extend(parse_linux_mountinfo(
        "60 24 259:2 /srv/data02 /data02 rw - ext4 /dev/nvme0n1p2 rw\n\
         61 24 259:5 /build /home/u/build rw - xfs /dev/nvme1n1 rw\n\
         62 24 259:6 / /a ro - xfs /dev/nvme2n1 rw\n",
    ));
    let measure = |path: &Path| match path.to_str()? {
        "/data02" => n252_measure(Path::new("/")),
        "/home/u/build" => n252_measure(Path::new("/data00")),
        "/a" => n252_measure(Path::new("/data01")),
        _ => n252_measure(path),
    };
    let inventory = DiskInventory::of(mounts, measure, |_| DiskClass::Unknown);
    let points: Vec<String> = summary(&inventory)
        .into_iter()
        .map(|(point, ..)| point)
        .collect();
    assert_eq!(points, ["/", "/boot/efi", "/data00", "/data01", "/dev/shm"]);
    assert_eq!(on(&inventory, "/data02/x").as_deref(), Some("/"));
    assert_eq!(
        on(&inventory, "/home/u/build/target").as_deref(),
        Some("/data00")
    );
    assert_eq!(
        on(&inventory, "/a/x").as_deref(),
        Some("/data01"),
        "the writable /data01 names the disk, not the shorter read-only /a"
    );
    assert!(!inventory.disks[3].read_only);
}

/// Of mounts stacked on one point only the topmost is there: the initramfs
/// `rootfs` under the real `/`, a disk under another disk, a disk under an
/// overlay, and a disk under a tmpfs, whose reading is the tmpfs's.
#[test]
fn of_mounts_stacked_on_one_point_only_the_topmost_is_a_disk() {
    let mounts = parse_linux_mountinfo(
        "1 1 0:2 / / rw - rootfs rootfs rw\n\
         24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
         50 24 8:1 / /mnt/x rw - xfs /dev/sda1 rw\n\
         51 24 8:17 / /mnt/x rw - xfs /dev/sdb1 rw\n\
         52 24 8:33 / /mnt/y rw - xfs /dev/sdc1 rw\n\
         53 24 0:60 / /mnt/y rw - overlay overlay rw\n\
         54 24 8:49 / /mnt/z rw - xfs /dev/sdd1 rw\n\
         55 24 0:61 / /mnt/z rw - tmpfs tmpfs rw\n",
    );
    let measure = |path: &Path| match path.to_str()? {
        "/mnt/x" => Some(stat(1000 * GIB, 0, 1000 * GIB)),
        "/mnt/y" => Some(stat(3584 * GIB, 0, 3584 * GIB)),
        "/mnt/z" => Some(stat(8 * GIB, 0, 8 * GIB)),
        _ => n252_measure(path),
    };
    let inventory = DiskInventory::of(mounts, measure, |_| DiskClass::Unknown);
    assert_eq!(
        summary(&inventory),
        [
            ("/".to_string(), MountRole::Root, false),
            ("/mnt/x".to_string(), MountRole::Data, false),
            ("/mnt/z".to_string(), MountRole::Memory, false),
        ],
        "rootfs, /dev/sda1 and the disks under the overlay and the tmpfs are hidden"
    );
    let devices: Vec<&str> = inventory
        .disks
        .iter()
        .map(|disk| disk.device.as_str())
        .collect();
    assert_eq!(devices, ["/dev/nvme0n1p2", "/dev/sdb1", "tmpfs"]);
    assert_eq!(
        inventory.root().map(|root| root.figures.total_bytes),
        Some(99 * GIB)
    );
    assert_eq!(
        on(&inventory, "/mnt/y/x"),
        None,
        "under an overlay: no disk"
    );
    let points: Vec<String> = watched(&inventory, &[], as_given)
        .into_iter()
        .map(|place| place.path.display().to_string())
        .collect();
    assert_eq!(points, ["/", "/mnt/x"], "each point watched once");
}

/// A root disk that reads no capacity makes no disk big, `/boot/efi` a data
/// disk, nor any disk roomier by size: only by 100 GiB more room.
#[test]
fn a_root_disk_of_no_capacity_makes_no_disk_big_or_roomier_by_its_size() {
    let inventory = |data01_avail: u64| {
        let measure = move |path: &Path| match path.to_str()? {
            "/" => Some(stat(0, 0, 0)),
            "/data00" | "/var/lib/docker" => Some(stat(3584 * GIB, 3574 * GIB, 10 * GIB)),
            "/data01" => Some(stat(3584 * GIB, 3584 * GIB - data01_avail, data01_avail)),
            _ => n252_measure(path),
        };
        DiskInventory::of(parse_linux_mountinfo(N252_MOUNTINFO), measure, |_| {
            DiskClass::Unknown
        })
    };
    let small = inventory(20 * GIB);
    assert_eq!(
        summary(&small)[1],
        ("/boot/efi".to_string(), MountRole::Other, false)
    );
    let tmpdir = [heavy(Heavy::Tmpdir, "/tmp")];
    let found = findings(&small, None, &tmpdir, as_given);
    assert!(found.is_empty(), "20 GiB more is not roomier: {found:?}");
    let kinds: Vec<&str> = findings(&inventory(200 * GIB), None, &tmpdir, as_given)
        .iter()
        .map(PlacementFinding::kind)
        .collect();
    assert_eq!(kinds, ["root_disk_misuse"], "200 GiB more is");
}

/// Mac24: the sealed system snapshot `/` and the data volume of one APFS
/// container are one disk, the root disk, named by the writable data
/// volume; the volumes macOS keeps for itself, devfs and the automounter
/// are none.
#[test]
fn mac24s_system_snapshot_and_data_volume_are_one_root_disk() {
    let inventory = mac24();
    assert_eq!(
        summary(&inventory),
        [("/System/Volumes/Data".to_string(), MountRole::Root, false)]
    );
    let root = &inventory.disks[0];
    assert_eq!(root.device, "/dev/disk3s5");
    assert_eq!(root.fs_type, None, "df does not say");
    assert_eq!(root.figures.avail_bytes, 7_549_747 * 1024);
    assert_eq!(root.figures.used_pct(), 99);
    for path in [
        "/Users/flora/spawn-ws",
        "/private/var/folders/xy/T",
        "/System/Volumes/Data/x",
    ] {
        assert_eq!(
            on(&inventory, path).as_deref(),
            Some("/System/Volumes/Data"),
            "{path}"
        );
    }
    assert_eq!(on(&inventory, "/dev/null"), None);
}

#[test]
fn an_external_volume_twice_the_root_disk_is_a_data_disk_and_a_small_one_another() {
    let mut mounts = parse_df_pk(super::MAC24_DF);
    mounts.extend(parse_df_pk(
        "/dev/disk5s1 1953513560 102400000 1851113560 6% /Volumes/Big Disk\n\
         /dev/disk6s1 60000000 1000000 59000000 2% /Volumes/Stick\n",
    ));
    let measure = |path: &Path| match path.to_str()? {
        "/Volumes/Big Disk" => Some(stat(
            1_953_513_560 * 1024,
            102_400_000 * 1024,
            1_851_113_560 * 1024,
        )),
        "/Volumes/Stick" => Some(stat(60_000_000 * 1024, 1_000_000 * 1024, 59_000_000 * 1024)),
        _ => mac24_measure(path),
    };
    let inventory = DiskInventory::of(mounts, measure, |_| DiskClass::Unknown);
    assert_eq!(
        summary(&inventory),
        [
            ("/System/Volumes/Data".to_string(), MountRole::Root, false),
            ("/Volumes/Big Disk".to_string(), MountRole::Data, false),
            ("/Volumes/Stick".to_string(), MountRole::Other, false),
        ]
    );
}

#[test]
fn a_tmpfs_is_memory_when_writable_and_a_gib_or_more_and_on_no_disk_otherwise() {
    let mut mounts = parse_linux_mountinfo(N252_MOUNTINFO);
    mounts.extend(parse_linux_mountinfo(
        "70 24 0:70 / /tmp rw - tmpfs tmpfs rw\n\
         71 24 0:71 / /mnt/ram ro - tmpfs tmpfs rw\n\
         72 24 0:72 / /mnt/fast rw - tmpfs tmpfs rw\n",
    ));
    let measure = |path: &Path| match path.to_str()? {
        "/tmp" => Some(stat(480 * MIB, 0, 480 * MIB)),
        "/mnt/ram" => Some(stat(64 * GIB, 0, 64 * GIB)),
        "/mnt/fast" => Some(stat(GIB, 0, GIB)),
        _ => n252_measure(path),
    };
    let inventory = DiskInventory::of(mounts, measure, |_| DiskClass::Unknown);
    let memory: Vec<&Path> = inventory
        .disks
        .iter()
        .filter(|disk| disk.role == MountRole::Memory)
        .map(|disk| disk.mount_point.as_path())
        .collect();
    assert_eq!(
        memory,
        [Path::new("/dev/shm"), Path::new("/mnt/fast")],
        "a tmpfs under /mnt is memory, not a data disk"
    );
    assert_eq!(
        on(&inventory, "/tmp/spawn-gate.x"),
        None,
        "a 480 MiB /tmp is RAM too small to count, and no disk either"
    );
    assert_eq!(on(&inventory, "/mnt/ram/x"), None, "a read-only tmpfs");
}

#[test]
fn the_media_is_the_kernels_rotational_hint_and_used_pct_is_dfs_rounded_up() {
    assert_eq!(DiskClass::of_hint("0\n"), DiskClass::NonRotational);
    assert_eq!(DiskClass::of_hint("1\n"), DiskClass::Rotational);
    assert_eq!(DiskClass::of_hint(""), DiskClass::Unknown);
    let inventory = DiskInventory::of(
        parse_linux_mountinfo(N252_MOUNTINFO),
        n252_measure,
        |mount| {
            if mount.filesystem == "259:2" {
                DiskClass::NonRotational
            } else {
                DiskClass::Rotational
            }
        },
    );
    assert_eq!(inventory.disks[0].media, DiskClass::NonRotational);
    assert_eq!(inventory.disks[2].media, DiskClass::Rotational);
    let figures = |used_bytes, avail_bytes| Figures {
        total_bytes: 100,
        used_bytes,
        avail_bytes,
        inodes: None,
    };
    assert_eq!(figures(40, 55).used_pct(), 43);
    assert_eq!(figures(0, 0).used_pct(), 0);
    assert_eq!(figures(7, 0).used_pct(), 100);
}
