#![cfg(test)]
//! The watch over this host's disks: the root disk read though no configured
//! place is on it, Mac24's full data volume, a finding logged once when it
//! appears and once when it is over, and a disk that went.

use super::{
    DiskClass, DiskInventory, GIB, Heavy, Monitor, N252_MOUNTINFO, N252_TMPDIR_MISUSE, Place,
    THRESHOLDS, as_given, heavy, mac24, measured, n252, n252_measure, n252_with,
    parse_linux_mountinfo, place,
};
use serde_json::json;
use std::path::{Path, PathBuf};

fn shown(monitor: &Monitor) -> Vec<(&'static str, String)> {
    monitor
        .watched()
        .into_iter()
        .map(|place| (place.label, place.path.display().to_string()))
        .collect()
}

/// The workspace on `/data00` and `TMPDIR` on a tmpfs: `/` is read all the
/// same, so a full root disk is recorded, and holds new executions, before
/// `ENOSPC`.
#[test]
fn the_root_disk_is_watched_and_held_under_its_floor_when_no_configured_place_is_on_it() {
    let inventory = n252_with(|mounts| {
        mounts.extend(parse_linux_mountinfo(
            "70 24 0:70 / /tmp rw - tmpfs tmpfs rw\n",
        ));
    });
    let workspace = Path::new("/data00/spawn/workspaces");
    let configured = vec![
        Place {
            label: "workspace",
            path: workspace.to_path_buf(),
        },
        Place {
            label: "tmpdir",
            path: PathBuf::from("/tmp"),
        },
    ];
    let mut monitor = Monitor::with(configured, THRESHOLDS).watching_disks(Some(workspace));
    assert!(monitor.take(&inventory, None, &[], as_given).is_empty());
    assert_eq!(
        shown(&monitor),
        [
            ("workspace", "/data00/spawn/workspaces".to_string()),
            ("tmpdir", "/tmp".to_string()),
            ("root", "/".to_string()),
            ("data", "/data01".to_string()),
        ]
    );
    let low = monitor.observe_measured(vec![measured("root", "/", 19 * GIB, 99 * GIB)]);
    assert_eq!(low.len(), 1);
    assert_eq!(
        (&low[0]["label"], &low[0]["path"], &low[0]["state"]),
        (&json!("root"), &json!("/"), &json!("low"))
    );
    monitor.remember(low[0].clone(), 1, 1);
    assert!(!monitor.below_floor());
    let held = monitor.observe_measured(vec![measured("root", "/", 2 * GIB - 1, 99 * GIB)]);
    assert!(held.is_empty(), "still low: recorded once");
    assert!(
        monitor.below_floor(),
        "the root disk under its floor holds new executions"
    );
}

/// Mac24's one APFS container at 99%: watched as the root disk at its data
/// volume, recorded low at 7.2 GiB free, held under the floor; with the
/// workspace on it, the workspace's place reads it and no second one does.
#[test]
fn mac24s_full_data_volume_is_recorded_low_and_held_under_its_floor() {
    let mut monitor = Monitor::with(Vec::new(), THRESHOLDS).watching_disks(None);
    monitor.take(&mac24(), None, &[], as_given);
    assert_eq!(
        shown(&monitor),
        [("root", "/System/Volumes/Data".to_string())]
    );
    let total = 482_797_652 * 1024;
    let data = "/System/Volumes/Data";
    let low = monitor.observe_measured(vec![measured("root", data, 7_549_747 * 1024, total)]);
    assert_eq!(low[0]["state"], "low");
    assert_eq!(low[0]["warn_bytes"], json!(20 * GIB));
    assert_eq!(low[0]["floor_bytes"], json!(2 * GIB));
    monitor.remember(low[0].clone(), 1, 1);
    assert!(
        !monitor.below_floor(),
        "7.2 GiB free is over the 2 GiB floor"
    );
    monitor.observe_measured(vec![measured("root", data, GIB, total)]);
    assert!(monitor.below_floor());

    let workspace = Path::new("/Users/flora/spawn-ws");
    let mut covered = Monitor::with(vec![place("/Users/flora/spawn-ws")], THRESHOLDS)
        .watching_disks(Some(workspace));
    covered.take(&mac24(), None, &[], as_given);
    assert_eq!(
        shown(&covered),
        [("workspace", "/Users/flora/spawn-ws".to_string())]
    );
}

#[test]
fn a_finding_is_logged_when_it_appears_and_when_it_is_over_and_never_while_it_holds() {
    let tmpdir = [heavy(Heavy::Tmpdir, "/tmp")];
    let mut monitor = Monitor::with(Vec::new(), THRESHOLDS).watching_disks(None);
    assert_eq!(
        monitor.take(&n252(), None, &tmpdir, as_given),
        [format!("placement: {N252_TMPDIR_MISUSE}")]
    );
    assert!(monitor.take(&n252(), None, &tmpdir, as_given).is_empty());
    let fuller = DiskInventory::of(
        parse_linux_mountinfo(N252_MOUNTINFO),
        |path| {
            n252_measure(path).map(|mut stat| {
                stat.figures.avail_bytes = stat.figures.avail_bytes.saturating_sub(GIB);
                stat
            })
        },
        |_| DiskClass::Unknown,
    );
    assert!(
        monitor.take(&fuller, None, &tmpdir, as_given).is_empty(),
        "its bytes moved: the same finding"
    );
    let moved = [heavy(Heavy::Tmpdir, "/data01/tmp")];
    assert_eq!(
        monitor.take(&n252(), None, &moved, as_given),
        ["placement: tmpdir /tmp: root_disk_misuse is over"]
    );
}

#[test]
fn a_disks_low_record_is_closed_once_it_went_and_never_before_an_inventory_was_read() {
    let low = json!({"type": "host.disk", "label": "data", "path": "/data01", "state": "low",
                     "free_bytes": GIB, "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB});
    let mut monitor =
        Monitor::with(vec![place("/data00/spawn/workspaces")], THRESHOLDS).watching_disks(None);
    monitor.remember(low, 7, 70);
    assert!(
        monitor.unwatched().is_empty(),
        "no inventory read yet: which disks are watched is not known"
    );
    monitor.take(&n252(), None, &[], as_given);
    assert!(monitor.unwatched().is_empty(), "/data01 is watched");
    let unplugged = n252_with(|mounts| mounts.retain(|mount| mount.point != Path::new("/data01")));
    monitor.take(&unplugged, None, &[], as_given);
    let closing = monitor.unwatched();
    assert_eq!(closing.len(), 1);
    assert_eq!(
        (&closing[0]["path"], &closing[0]["reason"]),
        (&json!("/data01"), &json!("unwatched"))
    );
}
