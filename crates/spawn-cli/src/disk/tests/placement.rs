#![cfg(test)]
//! Where the heavy paths sit: N252's `TMPDIR` on its small root disk,
//! Mac24's one full disk and small RAM, and N199's idle RAM, with the
//! disks the loop watches and the tiers `spawn storage disks` prints.

use super::{
    DiskClass, DiskInventory, Figures, GIB, Heavy, HeavyPath, HostRam, Inodes, MAC24_MEMSIZE,
    MAC24_VM_STAT, MountRole, N199_MEMINFO, N252_MOUNTINFO, N252_TMPDIR_MISUSE, Place,
    PlacementFinding, Statvfs, Tiers, USAGE, as_given, command, findings, gib, heavy, mac24, n252,
    n252_measure, n252_with, parse_linux_mountinfo, stat, watched,
};
use serde_json::json;
use std::path::{Path, PathBuf};

/// N252's heavy paths: the workspace root and the toolchain on `/data00`,
/// `TMPDIR` on `/`, no `CARGO_TARGET_DIR`.
fn n252_paths() -> Vec<HeavyPath> {
    vec![
        heavy(Heavy::Workspace, "/data00/spawn/workspaces"),
        heavy(Heavy::Tmpdir, "/tmp"),
        heavy(Heavy::CargoHome, "/data00/spawn-toolchain/cargo"),
        heavy(Heavy::RustupHome, "/data00/spawn-toolchain/rustup"),
    ]
}

fn n199_ram() -> HostRam {
    HostRam::from_meminfo(N199_MEMINFO).expect("N199's /proc/meminfo reads")
}

#[test]
fn n252s_tmpdir_on_its_root_disk_is_misuse_and_data01_with_the_most_room_is_recommended() {
    let found = findings(&n252(), None, &n252_paths(), as_given);
    assert_eq!(
        found,
        [PlacementFinding::RootDiskMisuse {
            path_label: "tmpdir",
            configured_path: PathBuf::from("/tmp"),
            resolved_mount: PathBuf::from("/"),
            root_avail_bytes: 55 * GIB,
            recommended_mount: PathBuf::from("/data01"),
            recommended_avail_bytes: 3174 * GIB,
        }]
    );
    assert_eq!(found[0].line(), N252_TMPDIR_MISUSE);
}

#[test]
fn a_read_only_data_disk_is_never_recommended() {
    let read_only = |keys: &'static [&'static str]| {
        n252_with(move |mounts| {
            for mount in mounts
                .iter_mut()
                .filter(|mount| keys.contains(&mount.filesystem.as_str()))
            {
                mount.read_only = true;
            }
        })
    };
    let found = findings(&read_only(&["259:6"]), None, &n252_paths(), as_given);
    let recommended: Vec<(&Path, u64)> = found
        .iter()
        .filter_map(|finding| match finding {
            PlacementFinding::RootDiskMisuse {
                recommended_mount,
                recommended_avail_bytes,
                ..
            } => Some((recommended_mount.as_path(), *recommended_avail_bytes)),
            PlacementFinding::IdleMemoryTier { .. } => None,
        })
        .collect();
    assert_eq!(
        recommended,
        [(Path::new("/data00"), 1638 * GIB)],
        "/data01 read-only: /data00 has the most room of the writable ones"
    );
    let none = findings(
        &read_only(&["259:5", "259:6"]),
        None,
        &n252_paths(),
        as_given,
    );
    assert!(none.is_empty(), "no writable data disk: {none:?}");
}

#[test]
fn mac24s_one_full_disk_and_small_ram_make_no_finding() {
    let ram = HostRam::from_vm_stat(MAC24_MEMSIZE, MAC24_VM_STAT).expect("Mac24's RAM reads");
    assert_eq!(ram.total_bytes, 24 * GIB);
    assert_eq!(ram.avail_bytes, 517_065 * 16_384);
    assert_eq!(ram.swap, None);
    assert_eq!(
        ram.ephemeral_budget(),
        0,
        "a 24 GiB laptop keeps all of its RAM"
    );
    let paths = [
        heavy(Heavy::Workspace, "/Users/flora/spawn-ws"),
        heavy(Heavy::Tmpdir, "/private/var/folders/xy/T"),
        heavy(Heavy::CargoTargetDir, "/Users/flora/target"),
    ];
    let found = findings(&mac24(), Some(&ram), &paths, as_given);
    assert!(
        found.is_empty(),
        "no data disk to move to, no RAM to spare: {found:?}"
    );
}

/// N199's RAM (495 GiB, 488 GiB available) on a host with N252's disks:
/// RAM could hold each ephemeral path on a disk; a persistent one never.
#[test]
fn n199s_idle_ram_makes_an_idle_memory_tier_finding_for_each_ephemeral_path_on_disk() {
    let ram = n199_ram();
    assert_eq!((ram.total_bytes, ram.avail_bytes), (495 * GIB, 488 * GIB));
    assert_eq!(
        ram.swap.map(|swap| swap.total_bytes),
        Some(8_388_604 * 1024)
    );
    let budget = ram.ephemeral_budget();
    assert_eq!(
        budget,
        488 * GIB - 495 * GIB / 4,
        "a quarter of 495 GiB is kept"
    );
    assert!(budget > 350 * GIB);
    let paths = [
        heavy(Heavy::Workspace, "/data00/spawn/workspaces"),
        heavy(Heavy::Tmpdir, "/data01/tmp"),
        heavy(Heavy::CargoTargetDir, "/data00/target"),
        heavy(Heavy::Pgdata, "/data00/pg"),
    ];
    let idle = |label, path: &str, mount: &str| PlacementFinding::IdleMemoryTier {
        path_label: label,
        configured_path: PathBuf::from(path),
        resolved_mount: PathBuf::from(mount),
        ephemeral_ram_budget_bytes: budget,
        recommended_mount: Some(PathBuf::from("/dev/shm")),
    };
    assert_eq!(
        findings(&n252(), Some(&ram), &paths, as_given),
        [
            idle("tmpdir", "/data01/tmp", "/data01"),
            idle("cargo_target_dir", "/data00/target", "/data00"),
        ]
    );
    let on_shm = [heavy(Heavy::Tmpdir, "/dev/shm/spawn-tmp")];
    assert!(findings(&n252(), Some(&ram), &on_shm, as_given).is_empty());
    let both = findings(
        &n252(),
        Some(&ram),
        &[heavy(Heavy::Tmpdir, "/tmp")],
        as_given,
    );
    let kinds: Vec<&str> = both.iter().map(PlacementFinding::kind).collect();
    assert_eq!(
        kinds,
        ["root_disk_misuse", "idle_memory_tier"],
        "one path, both findings"
    );
    let no_shm = n252_with(|mounts| mounts.retain(|mount| mount.point != Path::new("/dev/shm")));
    let unmounted = findings(&no_shm, Some(&ram), &paths[1..2], as_given);
    assert_eq!(
        unmounted[0].line(),
        format!(
            "tmpdir /data01/tmp is on the disk /data01 while RAM could hold {} of ephemeral \
             files; no tmpfs is mounted for them",
            gib(budget)
        )
    );
}

#[test]
fn ram_is_worth_a_finding_from_64_gib_idle() {
    let ram = |avail_bytes| HostRam {
        total_bytes: 128 * GIB,
        avail_bytes,
        swap: None,
    };
    let tmpdir = [heavy(Heavy::Tmpdir, "/data01/tmp")];
    assert_eq!(ram(96 * GIB).ephemeral_budget(), 64 * GIB, "32 GiB kept");
    assert_eq!(
        findings(&n252(), Some(&ram(96 * GIB)), &tmpdir, as_given).len(),
        1
    );
    assert!(findings(&n252(), Some(&ram(96 * GIB - 1)), &tmpdir, as_given).is_empty());
}

#[test]
fn the_loop_watches_the_root_and_data_disks_that_hold_no_configured_place() {
    let place = |label, path: &str| Place {
        label,
        path: PathBuf::from(path),
    };
    let shown = |places: Vec<Place>| -> Vec<(&'static str, String)> {
        places
            .into_iter()
            .map(|place| (place.label, place.path.display().to_string()))
            .collect()
    };
    let configured = [
        place("workspace", "/data00/spawn/workspaces"),
        place("tmpdir", "/tmp"),
    ];
    assert_eq!(
        shown(watched(&n252(), &configured, as_given)),
        [("data", "/data01".to_string())],
        "/ holds TMPDIR and /data00 the workspace; /boot/efi and /dev/shm are no room to watch"
    );
    let on_shm = [
        place("workspace", "/data00/spawn/workspaces"),
        place("tmpdir", "/dev/shm/tmp"),
    ];
    assert_eq!(
        shown(watched(&n252(), &on_shm, as_given)),
        [("root", "/".to_string()), ("data", "/data01".to_string())]
    );
}

/// A read-only data disk takes none of the fleet's files: full (an ISO
/// image), it is no room running out, so the loop never watches it, and
/// never holds new executions for it.
#[test]
fn a_full_read_only_data_disk_is_never_watched() {
    let mut mounts = parse_linux_mountinfo(N252_MOUNTINFO);
    mounts.extend(parse_linux_mountinfo(
        "60 24 11:0 / /mnt/iso ro - iso9660 /dev/sr0 ro\n",
    ));
    let measure = |path: &Path| match path.to_str()? {
        "/mnt/iso" => Some(Statvfs {
            read_only: true,
            ..stat(4 * GIB, 4 * GIB, 0)
        }),
        _ => n252_measure(path),
    };
    let inventory = DiskInventory::of(mounts, measure, |_| DiskClass::Unknown);
    let iso = inventory
        .disks
        .iter()
        .find(|disk| disk.mount_point == Path::new("/mnt/iso"));
    assert_eq!(
        iso.map(|disk| (disk.role, disk.read_only)),
        Some((MountRole::Data, true))
    );
    let points: Vec<String> = watched(&inventory, &[], as_given)
        .into_iter()
        .map(|place| place.path.display().to_string())
        .collect();
    assert_eq!(points, ["/", "/data00", "/data01"]);
}

#[test]
fn the_tiers_say_the_ram_each_disk_and_each_finding_and_null_what_could_not_be_read() {
    let measure = |_: &Path| {
        Some(Statvfs {
            figures: Figures {
                total_bytes: 99 * GIB,
                used_bytes: 40 * GIB,
                avail_bytes: 55 * GIB,
                inodes: Some(Inodes {
                    total: 6_553_600,
                    free: 5_000_000,
                }),
            },
            read_only: false,
        })
    };
    let root = parse_linux_mountinfo("24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n");
    let inventory = DiskInventory::of(root, measure, |_| DiskClass::NonRotational);
    let tiers = Tiers::of(Some(n199_ram()), Ok(inventory), &[], as_given).json();
    assert_eq!(
        tiers,
        json!({
            "ram": {"total_bytes": 495 * GIB, "avail_bytes": 488 * GIB,
                    "swap_total_bytes": 8_388_604_u64 * 1024,
                    "swap_free_bytes": 8_388_604_u64 * 1024,
                    "ephemeral_ram_budget_bytes": 488 * GIB - 495 * GIB / 4},
            "disks": [{"device": "/dev/nvme0n1p2", "mount_point": "/", "fs_type": "ext4",
                       "read_only": false, "role": "root", "media": "non_rotational",
                       "total_bytes": 99 * GIB, "used_bytes": 40 * GIB, "avail_bytes": 55 * GIB,
                       "used_pct": 43, "inodes_total": 6_553_600, "inodes_free": 5_000_000}],
            "placement": [],
        })
    );
    let misuse = Tiers::of(None, Ok(n252()), &n252_paths(), as_given);
    assert_eq!(
        misuse.json()["placement"],
        json!([{"finding": "root_disk_misuse", "path_label": "tmpdir", "configured_path": "/tmp",
                "resolved_mount": "/", "root_avail_bytes": 55 * GIB,
                "recommended_mount": "/data01", "recommended_avail_bytes": 3174 * GIB}])
    );
    let text = misuse.text().expect("the disks were read");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 7, "{text}");
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        [
            "/",
            "root",
            "ext4",
            "unknown",
            "rw",
            "55.0",
            "GiB",
            "free",
            "of",
            "99.0",
            "GiB,",
            "43%",
            "used",
            "/dev/nvme0n1p2"
        ]
    );
    assert_eq!(lines[5], "ram: not read");
    assert_eq!(lines[6], format!("placement: {N252_TMPDIR_MISUSE}"));
    let unread = Tiers::of(None, Err("df: exit status: 1".to_string()), &[], as_given);
    assert_eq!(
        unread.json(),
        json!({"ram": null, "disks": null, "placement": null})
    );
    assert_eq!(unread.text(), Err("df: exit status: 1".to_string()));
}

#[test]
fn spawn_storage_disks_takes_json_and_nothing_else() {
    for words in [&["--root", "/x"][..], &["extra"], &["--json", "x"]] {
        let rest: Vec<String> = words.iter().map(|word| (*word).to_string()).collect();
        let error = command(&rest).expect_err("refused");
        assert!(error.ends_with(USAGE), "{error}");
    }
}
