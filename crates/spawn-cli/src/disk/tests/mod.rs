#![cfg(test)]
//! Disk subsystem contract matrix: mounts, inventory, placement/RAM/tiers, room/thresholds,
//! monitor/watch (including live PG), and supervisor escalations.

use std::path::{Path, PathBuf};

use serde_json::json;
use spawn_core::command::CommandAction;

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
use crate::dispatch::{Order, Why};

const TH: Thresholds = Thresholds {
    warn: 20 * GIB,
    floor: 2 * GIB,
};
const MISUSE: &str =
    "tmpdir /tmp is on the root disk / (55.0 GiB free); /data01 has 3174.0 GiB free";
const MTAB: &str = "\
24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
27 25 0:24 / /dev/shm rw - tmpfs tmpfs rw\n\
31 24 0:21 / /proc rw - proc proc rw\n\
32 24 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw\n\
40 24 259:5 / /data00 rw - xfs /dev/nvme1n1 rw\n\
41 24 259:6 / /data01 rw - xfs /dev/nvme2n1 rw\n\
45 24 259:5 /docker /var/lib/docker rw - xfs /dev/nvme1n1 rw\n\
46 45 0:50 / /var/lib/docker/overlay2/4f1c/merged rw - overlay overlay rw\n";
const MAC_DF: &str = "\
Filesystem 1024-blocks Used Available Capacity iused ifree %iused Mounted on\n\
/dev/disk3s1s1 482797652 17589736 7549747 70% 453019 75497470 1% /\n\
devfs 201 201 0 100% 698 0 100% /dev\n\
/dev/disk3s6 482797652 2097172 7549747 22% 2 75497470 0% /System/Volumes/VM\n\
/dev/disk3s5 482797652 457000000 7549747 99% 3890744 75497470 5% /System/Volumes/Data\n\
map auto_home 0 0 0 100% 0 0 - /System/Volumes/Data/home\n";
const N199_MEM: &str = "MemTotal: 519045120 kB\nMemAvailable: 511705088 kB\n";
const MAC_VM: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
Pages free: 4914.\nPages active: 513013.\nPages inactive: 511217.\n\
Pages speculative: 934.\nPages wired down: 172350.\nPages purgeable: 2668.\n";

fn place(p: &str) -> Place {
    Place {
        label: "workspace",
        path: p.into(),
    }
}
fn reading(p: &str, free: u64) -> Reading {
    Reading {
        place: place(p),
        free,
    }
}
fn meas(label: &'static str, p: &str, free: u64, total: u64) -> Measured {
    let reading = Reading {
        place: Place {
            label,
            path: p.into(),
        },
        free,
    };
    Measured {
        reading,
        total: Some(total),
    }
}
fn stat(t: u64, u: u64, a: u64) -> Statvfs {
    let figures = Figures {
        total_bytes: t,
        used_bytes: u,
        avail_bytes: a,
        inodes: None,
    };
    Statvfs {
        figures,
        read_only: false,
    }
}
fn id_path(p: &Path) -> PathBuf {
    p.to_path_buf()
}
fn heavy(h: Heavy, p: &str) -> HeavyPath {
    HeavyPath {
        heavy: h,
        path: p.into(),
    }
}
fn n252_m(p: &Path) -> Option<Statvfs> {
    let (t, u, a) = match p.to_str()? {
        "/" => (99 * GIB, 40 * GIB, 55 * GIB),
        "/boot/efi" => (512 * MIB, 6 * MIB, 506 * MIB),
        "/data00" | "/var/lib/docker" => (3584 * GIB, 1946 * GIB, 1638 * GIB),
        "/data01" => (3584 * GIB, 410 * GIB, 3174 * GIB),
        "/dev/shm" => (125 * GIB, 0, 125 * GIB),
        _ => return None,
    };
    Some(stat(t, u, a))
}
fn n252_with(edit: impl FnOnce(&mut Vec<Mount>)) -> DiskInventory {
    let mut m = parse_linux_mountinfo(MTAB);
    edit(&mut m);
    DiskInventory::of(m, n252_m, |_| DiskClass::Unknown)
}
fn n252() -> DiskInventory {
    n252_with(|_| {})
}
fn mac_m(p: &Path) -> Option<Statvfs> {
    let tot = 482_797_652 * 1024;
    let avail = 7_549_747 * 1024;
    match p.to_str()? {
        "/" => Some(Statvfs {
            read_only: true,
            ..stat(tot, 17_589_736 * 1024, avail)
        }),
        "/System/Volumes/Data" => Some(stat(tot, 457_000_000 * 1024, avail)),
        _ => None,
    }
}
fn mac24() -> DiskInventory {
    DiskInventory::of(parse_df_pk(MAC_DF), mac_m, |_| DiskClass::Unknown)
}
fn sum(i: &DiskInventory) -> Vec<(String, MountRole, bool)> {
    i.disks
        .iter()
        .map(|d| (d.mount_point.display().to_string(), d.role, d.read_only))
        .collect()
}
fn on(i: &DiskInventory, p: &str) -> Option<String> {
    i.disk_of(Path::new(p))
        .map(|d| d.mount_point.display().to_string())
}

#[test]
fn mounts_parsing_classification_and_lookup_contract() {
    let raw = "24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
        33 24 7:0 / /snap/c ro - squashfs /dev/loop0 ro\n\
        50 24 259:6 / /mnt/my\\040disk rw - xfs /dev/sdb1 ro\nbad\n51 24 0:60 / /x rw - \n";
    let parsed = parse_linux_mountinfo(raw);
    assert_eq!(parsed.len(), 3);
    assert_eq!(
        (parsed[2].point.to_str(), parsed[2].read_only),
        (Some("/mnt/my disk"), true)
    );
    let m24 = parse_df_pk(MAC_DF);
    assert_eq!(
        (
            m24.len(),
            m24[0].filesystem.as_str(),
            m24[4].device.as_str()
        ),
        (5, "/dev/disk3", "map auto_home")
    );
    let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
        /dev/disk10s2 100 10 90 6% /Volumes/Big Disk\n/dev/disk4 100 10 90 2% /Volumes/Raw\n";
    let plain = parse_df_pk(df);
    assert_eq!(plain[0].point.to_str(), Some("/Volumes/Big Disk"));
    assert_eq!(
        (plain[0].filesystem.as_str(), plain[1].filesystem.as_str()),
        ("/dev/disk10", "/dev/disk4")
    );

    let mk = |fs: Option<&str>, dev: &str, pt: &str| {
        Mount {
            device: dev.into(),
            point: pt.into(),
            fs_type: fs.map(str::to_string),
            read_only: false,
            filesystem: "0:1".into(),
        }
        .kind()
    };
    for fs in ["proc", "overlay", "squashfs", "nfs4", "virtiofs"] {
        assert_eq!(mk(Some(fs), "none", "/x"), Kind::Skipped);
    }
    for pt in ["/run", "/run/user/1000", "/dev"] {
        assert_eq!(mk(Some("tmpfs"), "tmpfs", pt), Kind::Skipped);
    }
    for pt in ["/dev/shm", "/tmp", "/mnt/ram"] {
        assert_eq!(mk(Some("tmpfs"), "tmpfs", pt), Kind::Memory);
    }
    assert_eq!(mk(Some("ext4"), "/dev/sda1", "/"), Kind::Disk);
    assert_eq!(mk(None, "/dev/disk3s5", "/System/Volumes/Data"), Kind::Disk);
    assert_eq!(
        mk(None, "/dev/disk3s6", "/System/Volumes/VM"),
        Kind::Skipped
    );
    assert_eq!(mk(None, "devfs", "/dev"), Kind::Skipped);

    let ms = parse_linux_mountinfo(MTAB);
    let mp = |p| mount_of(&ms, Path::new(p)).map(|m| m.point.display().to_string());
    assert_eq!(mp("/data00/ws").as_deref(), Some("/data00"));
    assert_eq!(mp("/data001/x").as_deref(), Some("/"));
    assert_eq!(mp("/var/lib/docker/v").as_deref(), Some("/var/lib/docker"));
    let stk = parse_linux_mountinfo(
        "1 0 8:1 / /mnt rw - ext4 /dev/sda1 rw\n2 1 8:17 / /mnt rw - ext4 /dev/sdb1 rw\n",
    );
    assert_eq!(
        mount_of(&stk, Path::new("/mnt/a")).map(|m| m.device.as_str()),
        Some("/dev/sdb1")
    );
    assert_eq!(mount_of(&[], Path::new("/x")), None);
}

#[test]
fn inventory_roles_folding_stacking_and_apfs_contract() {
    let inv = n252();
    let roles: Vec<_> = sum(&inv).into_iter().map(|(p, r, _)| (p, r)).collect();
    assert_eq!(roles.len(), 5);
    assert_eq!(roles[0], ("/".into(), MountRole::Root));
    assert_eq!(roles[2], ("/data00".into(), MountRole::Data));
    assert_eq!(roles[4], ("/dev/shm".into(), MountRole::Memory));
    assert_eq!(on(&inv, "/var/lib/docker/x").as_deref(), Some("/data00"));
    assert_eq!(on(&inv, "/tmp/x").as_deref(), Some("/"));
    assert_eq!(on(&inv, "/proc/self"), None);
    assert_eq!(on(&inv, "/var/lib/docker/overlay2/4f1c/merged/x"), None);

    let extra = "60 24 259:2 /srv/d2 /data02 rw - ext4 /dev/nvme0n1p2 rw\n\
        62 24 259:6 / /a ro - xfs /dev/nvme2n1 rw\n";
    let mut binds = parse_linux_mountinfo(MTAB);
    binds.extend(parse_linux_mountinfo(extra));
    let binv = DiskInventory::of(
        binds,
        |p| match p.to_str()? {
            "/data02" => n252_m(Path::new("/")),
            "/a" => n252_m(Path::new("/data01")),
            _ => n252_m(p),
        },
        |_| DiskClass::Unknown,
    );
    assert_eq!(on(&binv, "/data02/x").as_deref(), Some("/"));
    assert_eq!(on(&binv, "/a/x").as_deref(), Some("/data01"));

    let st_raw = "1 1 0:2 / / rw - rootfs rootfs rw\n24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
        50 24 8:1 / /mnt/x rw - xfs /dev/sda1 rw\n51 24 8:17 / /mnt/x rw - xfs /dev/sdb1 rw\n\
        52 24 8:33 / /mnt/y rw - xfs /dev/sdc1 rw\n53 24 0:60 / /mnt/y rw - overlay overlay rw\n\
        54 24 8:49 / /mnt/z rw - xfs /dev/sdd1 rw\n55 24 0:61 / /mnt/z rw - tmpfs tmpfs rw\n";
    let sinv = DiskInventory::of(
        parse_linux_mountinfo(st_raw),
        |p| match p.to_str()? {
            "/mnt/x" => Some(stat(1000 * GIB, 0, 1000 * GIB)),
            "/mnt/y" => Some(stat(3584 * GIB, 0, 3584 * GIB)),
            "/mnt/z" => Some(stat(8 * GIB, 0, 8 * GIB)),
            _ => n252_m(p),
        },
        |_| DiskClass::Unknown,
    );
    let devs: Vec<_> = sinv.disks.iter().map(|d| d.device.as_str()).collect();
    assert_eq!(devs, ["/dev/nvme0n1p2", "/dev/sdb1", "tmpfs"]);
    assert_eq!(on(&sinv, "/mnt/y/x"), None);

    let m24 = mac24();
    assert_eq!(
        sum(&m24),
        [("/System/Volumes/Data".into(), MountRole::Root, false)]
    );
    assert_eq!(m24.disks[0].figures.used_pct(), 99);
    assert_eq!(
        on(&m24, "/Users/f/ws").as_deref(),
        Some("/System/Volumes/Data")
    );
    assert_eq!(on(&m24, "/dev/null"), None);

    let mut tm = parse_linux_mountinfo(MTAB);
    tm.extend(parse_linux_mountinfo(
        "70 24 0:70 / /tmp rw - tmpfs tmpfs rw\n71 24 0:71 / /mnt/ram ro - tmpfs tmpfs rw\n\
         72 24 0:72 / /mnt/fast rw - tmpfs tmpfs rw\n",
    ));
    let tinv = DiskInventory::of(
        tm,
        |p| match p.to_str()? {
            "/tmp" => Some(stat(480 * MIB, 0, 480 * MIB)),
            "/mnt/ram" => Some(stat(64 * GIB, 0, 64 * GIB)),
            "/mnt/fast" => Some(stat(GIB, 0, GIB)),
            _ => n252_m(p),
        },
        |_| DiskClass::Unknown,
    );
    let mem: Vec<_> = tinv
        .disks
        .iter()
        .filter(|d| d.role == MountRole::Memory)
        .map(|d| d.mount_point.as_path())
        .collect();
    assert_eq!(mem, [Path::new("/dev/shm"), Path::new("/mnt/fast")]);
    assert_eq!(DiskClass::of_hint("0\n"), DiskClass::NonRotational);
    assert_eq!(DiskClass::of_hint("1\n"), DiskClass::Rotational);
    let pct = |u, a| {
        Figures {
            total_bytes: 100,
            used_bytes: u,
            avail_bytes: a,
            inodes: None,
        }
        .used_pct()
    };
    assert_eq!((pct(40, 55), pct(0, 0), pct(7, 0)), (43, 0, 100));
}

#[test]
fn placement_ram_watched_and_tiers_report_contract() {
    let paths = [
        heavy(Heavy::Workspace, "/data00/ws"),
        heavy(Heavy::Tmpdir, "/tmp"),
    ];
    let f = findings(&n252(), None, &paths, id_path);
    assert_eq!((f.len(), f[0].line().as_str()), (1, MISUSE));

    let ro = |keys: &'static [&'static str]| {
        n252_with(move |ms| {
            for m in ms
                .iter_mut()
                .filter(|m| keys.contains(&m.filesystem.as_str()))
            {
                m.read_only = true;
            }
        })
    };
    let f_ro = findings(&ro(&["259:6"]), None, &paths, id_path);
    assert!(
        matches!(&f_ro[0], PlacementFinding::RootDiskMisuse { recommended_mount, .. } if recommended_mount == Path::new("/data00"))
    );
    assert!(findings(&ro(&["259:5", "259:6"]), None, &paths, id_path).is_empty());

    let zero_root = |avail: u64| {
        DiskInventory::of(
            parse_linux_mountinfo(MTAB),
            move |p| match p.to_str()? {
                "/" => Some(stat(0, 0, 0)),
                "/data00" | "/var/lib/docker" => Some(stat(3584 * GIB, 3574 * GIB, 10 * GIB)),
                "/data01" => Some(stat(3584 * GIB, 3584 * GIB - avail, avail)),
                _ => n252_m(p),
            },
            |_| DiskClass::Unknown,
        )
    };
    assert!(findings(&zero_root(20 * GIB), None, &paths[1..2], id_path).is_empty());
    assert_eq!(
        findings(&zero_root(200 * GIB), None, &paths[1..2], id_path)[0].kind(),
        "root_disk_misuse"
    );

    let mram = HostRam::from_vm_stat("25769803776\n", MAC_VM).unwrap();
    assert_eq!(
        (mram.total_bytes, mram.avail_bytes, mram.ephemeral_budget()),
        (24 * GIB, 517_065 * 16_384, 0)
    );
    assert!(
        findings(
            &mac24(),
            Some(&mram),
            &[heavy(Heavy::Tmpdir, "/private/var/T")],
            id_path
        )
        .is_empty()
    );

    let nram = HostRam::from_meminfo(N199_MEM).unwrap();
    let budget = nram.ephemeral_budget();
    assert_eq!(budget, 488 * GIB - 495 * GIB / 4);
    let ep = [
        heavy(Heavy::Workspace, "/data00/ws"),
        heavy(Heavy::Tmpdir, "/data01/tmp"),
        heavy(Heavy::CargoTargetDir, "/data00/t"),
        heavy(Heavy::Pgdata, "/data00/pg"),
    ];
    assert_eq!(findings(&n252(), Some(&nram), &ep, id_path).len(), 2);
    assert!(
        findings(
            &n252(),
            Some(&nram),
            &[heavy(Heavy::Tmpdir, "/dev/shm/tmp")],
            id_path
        )
        .is_empty()
    );
    let both: Vec<_> = findings(&n252(), Some(&nram), &paths[1..2], id_path)
        .iter()
        .map(PlacementFinding::kind)
        .collect();
    assert_eq!(both, ["root_disk_misuse", "idle_memory_tier"]);
    let no_shm = n252_with(|ms| ms.retain(|m| m.point != Path::new("/dev/shm")));
    assert!(
        findings(&no_shm, Some(&nram), &ep[1..2], id_path)[0]
            .line()
            .contains(&format!(
                "hold {} of ephemeral files; no tmpfs",
                gib(budget)
            ))
    );
    let edge = HostRam {
        total_bytes: 128 * GIB,
        avail_bytes: 96 * GIB,
        swap: None,
    };
    assert_eq!(findings(&n252(), Some(&edge), &ep[1..2], id_path).len(), 1);
    let under = HostRam {
        avail_bytes: 96 * GIB - 1,
        ..edge
    };
    assert!(findings(&n252(), Some(&under), &ep[1..2], id_path).is_empty());
}

#[test]
fn watched_and_tiers_report_contract() {
    let paths = [
        heavy(Heavy::Workspace, "/data00/ws"),
        heavy(Heavy::Tmpdir, "/tmp"),
    ];
    let nram = HostRam::from_meminfo(N199_MEM).unwrap();
    let budget = nram.ephemeral_budget();
    let w_cov: Vec<_> = watched(
        &n252(),
        &[
            place("/data00/ws"),
            Place {
                label: "tmpdir",
                path: "/tmp".into(),
            },
        ],
        id_path,
    )
    .into_iter()
    .map(|p| p.path)
    .collect();
    assert_eq!(w_cov, [PathBuf::from("/data01")]);

    let root_inv = DiskInventory::of(
        parse_linux_mountinfo("24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n"),
        |_| {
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
        },
        |_| DiskClass::NonRotational,
    );
    let tj = Tiers::of(Some(nram), Ok(root_inv), &[], id_path).json();
    assert_eq!(
        (
            &tj["disks"][0]["inodes_free"],
            &tj["ram"]["ephemeral_ram_budget_bytes"]
        ),
        (&json!(5_000_000), &json!(budget))
    );
    let txt = Tiers::of(None, Ok(n252()), &paths, id_path).text().unwrap();
    assert!(txt.contains("ram: not read") && txt.contains(MISUSE));
    let err = Tiers::of(None, Err("df: fail".into()), &[], id_path);
    assert_eq!(
        (err.json(), err.text()),
        (
            json!({"ram":null,"disks":null,"placement":null}),
            Err("df: fail".into())
        )
    );
    for bad in [&["--root", "/x"][..], &["extra"], &["--json", "x"]] {
        let args: Vec<_> = bad.iter().map(|s| (*s).to_string()).collect();
        assert!(command(&args).unwrap_err().ends_with(USAGE));
    }
}

#[test]
fn room_thresholds_and_monitor_hysteresis_contract() {
    let sp = space(Path::new("/")).unwrap();
    assert!(sp.free > 0 && sp.total >= sp.free && free_bytes(Path::new("/")).unwrap() > 0);
    assert!(space(Path::new("/no/such/path")).is_err());
    assert_eq!(
        (places(Some(Path::new("/ws"))).len(), places(None).len()),
        (2, 1)
    );
    let rec = json!([{"path":"/","state":"low","free_bytes":5,"at_ms":9}]);
    let rep = report_of(&[place("/"), place("/no/such/path")], TH, &rec);
    assert!(rep[0]["free_bytes"].as_u64().unwrap() > 0 && rep[0]["recorded"]["state"] == "low");
    assert!(rep[1]["free_bytes"].is_null());

    assert_eq!(
        TH.effective_for(Some(480 * MIB)),
        Thresholds {
            warn: 96 * MIB,
            floor: 48 * MIB
        }
    );
    assert_eq!(recovery_margin_for(Some(480 * MIB)), 24 * MIB);
    assert_eq!(
        (
            TH.effective_for(Some(500 * GIB)),
            recovery_margin_for(Some(500 * GIB))
        ),
        (TH, RECOVERY_MARGIN)
    );
    assert_eq!(
        TH.effective_for(Some(25 * GIB)),
        Thresholds {
            warn: 5 * GIB,
            floor: 2 * GIB
        }
    );
    for tot in [64 * MIB, 10 * MIB, 2] {
        let e = TH.effective_for(Some(tot));
        assert!(e.floor > 0 && e.floor <= e.warn && e.warn + recovery_margin_for(Some(tot)) <= tot);
    }
    assert_eq!(
        (TH.effective_for(Some(0)), TH.effective_for(None)),
        (TH, TH)
    );
    let rp = report_place(
        &Place {
            label: "tmpdir",
            path: "/tmp".into(),
        },
        Some(Space {
            free: 470 * MIB,
            total: 480 * MIB,
        }),
        TH,
        &json!([]),
    );
    assert_eq!(
        (&rp["warn_bytes"], &rp["floor_bytes"]),
        (&json!(96 * MIB), &json!(48 * MIB))
    );
}

#[test]
fn monitor_hysteresis_and_hold_contract() {
    let (mut mon, mut states) = (Monitor::with(vec![place("/ws")], TH), Vec::new());
    for (i, free) in [
        25 * GIB,
        19 * GIB,
        10 * GIB,
        20 * GIB,
        20 * GIB + RECOVERY_MARGIN - 1,
        20 * GIB + RECOVERY_MARGIN,
        19 * GIB,
    ]
    .into_iter()
    .enumerate()
    {
        let idx = i64::try_from(i).unwrap();
        for r in mon.observe(vec![reading("/ws", free)]) {
            states.push(r["state"].as_str().unwrap().to_string());
            mon.remember(r, idx, idx);
        }
    }
    assert_eq!(states, ["low", "recovered", "low"]);

    let mut mt = Monitor::with(
        vec![Place {
            label: "tmpdir",
            path: "/tmp".into(),
        }],
        TH,
    );
    assert!(
        mt.observe_measured(vec![meas("tmpdir", "/tmp", 470 * MIB, 480 * MIB)])
            .is_empty()
    );
    let low = mt.observe_measured(vec![meas("tmpdir", "/tmp", 80 * MIB, 480 * MIB)]);
    mt.remember(low[0].clone(), 1, 1);
    assert!(
        !mt.below_floor()
            && mt
                .observe_measured(vec![meas("tmpdir", "/tmp", 40 * MIB, 480 * MIB)])
                .is_empty()
            && mt.below_floor()
    );
    assert!(
        mt.observe_measured(vec![meas("tmpdir", "/tmp", 119 * MIB, 480 * MIB)])
            .is_empty()
    );
    assert_eq!(
        mt.observe_measured(vec![meas("tmpdir", "/tmp", 120 * MIB, 480 * MIB)])[0]["state"],
        "recovered"
    );

    let mut mu = Monitor::with(vec![place("/ws")], TH);
    mu.remember(json!({"type":"host.disk","label":"workspace","path":"/old","state":"low","free_bytes":5*GIB,"warn_bytes":20*GIB,"floor_bytes":2*GIB}), 3, 10);
    let cl = mu.unwatched();
    assert_eq!(
        (cl.len(), &cl[0]["path"], &cl[0]["reason"]),
        (1, &json!("/old"), &json!("unwatched"))
    );
    mu.remember(cl[0].clone(), 6, 40);
    assert!(mu.unwatched().is_empty());
    let mk_o = |action| Order {
        agent_id: "a".into(),
        session_id: "s".into(),
        key: "k".into(),
        action,
        task: None,
    };
    let mut orders = vec![
        mk_o(CommandAction::Start {
            engine: "claude".into(),
            prompt: "go".into(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        }),
        mk_o(CommandAction::Input {
            text: "next".into(),
            tags: vec![],
        }),
        mk_o(CommandAction::Resume {
            prompt: None,
            model: None,
        }),
        mk_o(CommandAction::Stop {}),
    ];
    assert_eq!((hold_new_executions(&mut orders), orders.len()), (2, 2));
}

#[test]
fn disk_watch_pg_unwatched_and_escalations_contract() {
    let mut mw = Monitor::with(
        vec![
            place("/data00/ws"),
            Place {
                label: "tmpdir",
                path: "/tmp".into(),
            },
        ],
        TH,
    )
    .watching_disks(Some(Path::new("/data00/ws")));
    let inv_tmp = n252_with(|ms| {
        ms.extend(parse_linux_mountinfo(
            "70 24 0:70 / /tmp rw - tmpfs tmpfs rw\n",
        ));
    });
    assert!(mw.take(&inv_tmp, None, &[], id_path).is_empty());
    assert!(
        mw.watched()
            .iter()
            .any(|p| p.label == "root" && p.path == Path::new("/"))
    );

    let mut mp = Monitor::with(vec![], TH).watching_disks(None);
    let tmp_h = [heavy(Heavy::Tmpdir, "/tmp")];
    assert_eq!(
        mp.take(&n252(), None, &tmp_h, id_path),
        [format!("placement: {MISUSE}")]
    );
    assert!(mp.take(&n252(), None, &tmp_h, id_path).is_empty());
    let moved = [heavy(Heavy::Tmpdir, "/data01/tmp")];
    assert_eq!(
        mp.take(&n252(), None, &moved, id_path),
        ["placement: tmpdir /tmp: root_disk_misuse is over"]
    );
    mp.remember(json!({"type":"host.disk","label":"data","path":"/data01","state":"low","free_bytes":GIB,"warn_bytes":20*GIB,"floor_bytes":2*GIB}), 7, 70);
    mp.take(
        &n252_with(|ms| ms.retain(|m| m.point != Path::new("/data01"))),
        None,
        &[],
        id_path,
    );
    assert_eq!(mp.unwatched()[0]["path"], "/data01");

    let schema = spawn_postgres::testing::TestSchema::new("disk_unwatched");
    let store = schema.store();
    let rec = json!({"type":"host.disk","label":"workspace","path":"/removed/ws","state":"low","free_bytes":5*GIB,"warn_bytes":20*GIB,"floor_bytes":2*GIB});
    let low_id = store.host_record(&rec).unwrap();
    let zero = Thresholds { warn: 0, floor: 0 };
    assert_eq!(
        Monitor::with(vec![place("/")], zero).check(&store).unwrap(),
        ["disk: /removed/ws is no longer watched: its low record is closed"]
    );
    let latest = store.host_disk().unwrap();
    assert!(
        latest[0]["state"] == "recovered"
            && latest[0]["reason"] == "unwatched"
            && latest[0]["event_id"].as_i64().unwrap() > low_id
    );
    assert!(
        Monitor::with(vec![place("/")], zero)
            .check(&store)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn disk_and_gate_room_escalations_contract() {
    let day = 86_400_000_i64;
    let esc = escalations(
        &[
            json!({"type":"host.disk","label":"tmpdir","path":"/tmp","state":"low","free_bytes":5*GIB,"warn_bytes":20*GIB,"floor_bytes":2*GIB,"event_id":7,"at_ms":10*day}),
            json!({"type":"host.disk","label":"workspace","path":"/ws","state":"recovered","free_bytes":30*GIB,"event_id":9,"at_ms":10*day+5}),
            json!({"type":"host.disk","label":"workspace","path":"/old","state":"low","free_bytes":1,"event_id":3,"at_ms":8*day}),
            json!({"type":"host.disk","label":"workspace","path":"/back","state":"recovered","free_bytes":40*GIB,"event_id":2,"at_ms":8*day}),
        ],
        11 * day - 1,
    );
    let ids: Vec<_> = esc.iter().map(|i| (i.id.as_str(), i.why)).collect();
    assert_eq!(
        ids,
        [
            ("disk-7", Why::Disk),
            ("disk-9", Why::DiskRecovered),
            ("disk-3", Why::Disk)
        ]
    );
    assert!(
        esc[0]
            .line
            .contains("/tmp has 5.0 GiB free, under 20.0 GiB")
    );
    assert_eq!(esc[1].line, "workspace /ws has 30.0 GiB free again");

    let ge = gate_room_escalations(&[
        json!({"type":"task.gated","verdict":"no_room","escalate":true,"id":4,"check":"memory","measured":1500,"threshold":2048,"event_id":21,"mission":7}),
        json!({"type":"task.gated","verdict":"no_room","escalate":true,"id":5,"check":"database","measured":"53100","threshold":"probe","server":"/run/pg","event_id":22,"mission":8}),
        json!({"type":"task.gated","verdict":"no_room","escalate":true,"id":6,"check":"disk","free_kb":1_048_576,"min_gb":10,"tmpdir":"/tmp","event_id":23,"mission":9}),
        json!({"type":"task.gated","verdict":"no_room","escalate":true,"id":7,"check":"host scenario slot","measured":1_800_000,"threshold":2,"event_id":24,"mission":10}),
    ]);
    assert_eq!(ge.len(), 4);
    assert!(ge[0].line.starts_with("memory check:") && ge[1].line.starts_with("database check:"));
    assert!(
        ge[2].line.starts_with("disk check:")
            && ge[3].line.starts_with("host scenario slot check:")
    );
    assert!(ge.iter().all(|i| i.why == Why::GateRoom));
}
