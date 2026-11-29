#![cfg(test)]
//! The mount table's parsers on the text real hosts print, what each mount
//! holds, and which mount a path is on.

use super::{Kind, MAC24_DF, Mount, N252_MOUNTINFO, mount_of, parse_df_pk, parse_linux_mountinfo};
use std::path::{Path, PathBuf};

fn mount(device: &str, point: &str, fs_type: Option<&str>, read_only: bool, key: &str) -> Mount {
    Mount {
        device: device.to_string(),
        point: PathBuf::from(point),
        fs_type: fs_type.map(str::to_string),
        read_only,
        filesystem: key.to_string(),
    }
}

#[test]
fn mountinfo_gives_each_mount_with_its_key_and_read_only_flag_and_skips_a_broken_line() {
    let mounts = parse_linux_mountinfo(
        "24 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro\n\
         33 24 7:0 / /snap/core20/2318 ro,nodev,relatime shared:23 - squashfs /dev/loop0 ro\n\
         50 24 259:6 / /mnt/my\\040disk rw shared:2 master:7 - xfs /dev/sdb1 ro,attr2\n\
         not a mountinfo line\n\
         51 24 0:60 / /x rw - \n",
    );
    assert_eq!(
        mounts,
        [
            mount("/dev/nvme0n1p2", "/", Some("ext4"), false, "259:2"),
            mount(
                "/dev/loop0",
                "/snap/core20/2318",
                Some("squashfs"),
                true,
                "7:0"
            ),
            mount("/dev/sdb1", "/mnt/my disk", Some("xfs"), true, "259:6"),
        ],
        "ro in the mount's options or the filesystem's; `\\040` is a space"
    );
    assert_eq!(parse_linux_mountinfo(N252_MOUNTINFO).len(), 15);
}

#[test]
fn df_gives_device_and_mount_point_with_or_without_inode_columns() {
    let mac24 = parse_df_pk(MAC24_DF);
    assert_eq!(mac24.len(), 12, "the header is no mount");
    assert_eq!(
        mac24[0],
        mount("/dev/disk3s1s1", "/", None, false, "/dev/disk3")
    );
    assert_eq!(
        mac24[8],
        mount(
            "/dev/disk3s5",
            "/System/Volumes/Data",
            None,
            false,
            "/dev/disk3"
        ),
        "the volumes of an APFS container share its key"
    );
    assert_eq!(
        mac24[9],
        mount(
            "map auto_home",
            "/System/Volumes/Data/home",
            None,
            false,
            "map auto_home"
        ),
        "a device with a space, and `-` for the inode share"
    );
    let plain = parse_df_pk(
        "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
         /dev/disk10s2 1953513560 102400000 1851113560 6% /Volumes/Big Disk\n\
         /dev/disk4 1000 10 990 2% /Volumes/Raw\n\
         /dev/sda1 1000 10 990 2% /\n",
    );
    assert_eq!(
        plain,
        [
            mount(
                "/dev/disk10s2",
                "/Volumes/Big Disk",
                None,
                false,
                "/dev/disk10"
            ),
            mount("/dev/disk4", "/Volumes/Raw", None, false, "/dev/disk4"),
            mount("/dev/sda1", "/", None, false, "/dev/sda1"),
        ],
        "df -Pk: no inode columns, a mount point with a space, whole disks their own keys"
    );
}

#[test]
fn a_mount_is_a_disk_memory_or_skipped_by_its_type_and_place() {
    let kind = |fs_type: Option<&str>, device: &str, point: &str| {
        mount(device, point, fs_type, false, "0:1").kind()
    };
    for fs_type in [
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "cgroup",
        "cgroup2",
        "overlay",
        "squashfs",
        "nsfs",
        "autofs",
        "tracefs",
        "securityfs",
        "debugfs",
        "pstore",
        "efivarfs",
        "hugetlbfs",
        "mqueue",
        "fuse.lxcfs",
        "bpf",
        "nfs4",
        "fuse.sshfs",
        "virtiofs",
    ] {
        assert_eq!(
            kind(Some(fs_type), "none", "/x"),
            Kind::Skipped,
            "{fs_type}"
        );
    }
    for point in [
        "/run",
        "/run/user/1000",
        "/run/lock",
        "/dev",
        "/sys/fs/cgroup",
    ] {
        assert_eq!(
            kind(Some("tmpfs"), "tmpfs", point),
            Kind::Skipped,
            "{point}"
        );
    }
    for point in ["/dev/shm", "/tmp", "/mnt/ram", "/runner/tmp"] {
        assert_eq!(kind(Some("tmpfs"), "tmpfs", point), Kind::Memory, "{point}");
    }
    assert_eq!(kind(Some("ext4"), "/dev/sda1", "/"), Kind::Disk);
    assert_eq!(kind(Some("zfs"), "tank/data", "/tank"), Kind::Disk);
    assert_eq!(kind(Some("fuseblk"), "/dev/sdc1", "/mnt/win"), Kind::Disk);
    assert_eq!(
        kind(None, "/dev/disk3s5", "/System/Volumes/Data"),
        Kind::Disk
    );
    assert_eq!(kind(None, "/dev/disk5s1", "/Volumes/Big Disk"), Kind::Disk);
    assert_eq!(
        kind(None, "/dev/disk3s6", "/System/Volumes/VM"),
        Kind::Skipped
    );
    assert_eq!(
        kind(None, "/dev/disk1s3", "/System/Volumes/Hardware"),
        Kind::Skipped
    );
    assert_eq!(kind(None, "devfs", "/dev"), Kind::Skipped);
    assert_eq!(kind(None, "map auto_home", "/home"), Kind::Skipped);
}

#[test]
fn a_path_is_on_the_mount_of_its_longest_point_and_the_later_of_two_on_one_point() {
    let mounts = parse_linux_mountinfo(N252_MOUNTINFO);
    let on = |path: &str| {
        mount_of(&mounts, Path::new(path)).map(|mount| mount.point.display().to_string())
    };
    assert_eq!(on("/data00/spawn/workspaces").as_deref(), Some("/data00"));
    assert_eq!(
        on("/data001/x").as_deref(),
        Some("/"),
        "a name that only starts like a mount point is not under it"
    );
    assert_eq!(
        on("/var/lib/docker/volumes/v").as_deref(),
        Some("/var/lib/docker")
    );
    assert_eq!(on("/proc/self").as_deref(), Some("/proc"));
    assert_eq!(on("/tmp/spawn-gate.x").as_deref(), Some("/"));
    let stacked = parse_linux_mountinfo(
        "1 0 8:1 / /mnt rw - ext4 /dev/sda1 rw\n2 1 8:17 / /mnt rw - ext4 /dev/sdb1 rw\n",
    );
    assert_eq!(
        mount_of(&stacked, Path::new("/mnt/a")).map(|mount| mount.device.as_str()),
        Some("/dev/sdb1"),
        "the later mount hides the earlier"
    );
    assert_eq!(mount_of(&[], Path::new("/x")), None);
}
