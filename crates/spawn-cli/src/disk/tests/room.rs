#![cfg(test)]
//! A place's room: `statvfs(2)`, the places, the fleet view's report, and
//! the thresholds and recovery margin scaled to a filesystem's capacity.

use super::{
    GIB, MIB, Monitor, Place, RECOVERY_MARGIN, Space, THRESHOLDS, Thresholds, free_bytes, measured,
    place, places, recovery_margin_for, report_place, space,
};
use serde_json::json;
use std::path::{Path, PathBuf};

#[test]
fn statvfs_space_reads_free_and_total_bytes() {
    let root = space(Path::new("/")).expect("root filesystem");
    assert!(root.free > 0);
    assert!(root.total >= root.free);
    assert!(free_bytes(Path::new("/")).is_ok_and(|free| free > 0));
    assert!(space(Path::new("/no/such/path/at/all")).is_err());
    assert!(free_bytes(Path::new("/no/such/path/at/all")).is_err());
}

#[test]
fn the_places_are_the_workspace_root_and_tmpdir() {
    let labels: Vec<&str> = places(Some(Path::new("/ws")))
        .iter()
        .map(|place| place.label)
        .collect();
    assert_eq!(labels, ["workspace", "tmpdir"]);
    assert_eq!(places(None).len(), 1);
}

#[test]
fn the_report_shows_free_space_now_and_the_latest_record() {
    let records = json!([{"path": "/", "state": "low", "free_bytes": 5, "at_ms": 9}]);
    let report = super::report_of(
        &[place("/"), place("/no/such/path/at/all")],
        THRESHOLDS,
        &records,
    );
    assert!(
        report[0]["free_bytes"]
            .as_u64()
            .is_some_and(|free| free > 0)
    );
    let root_total = report[0]["total_bytes"].as_u64();
    assert!(root_total.is_some_and(|total| total > 0));
    let expected_root = THRESHOLDS.effective_for(root_total);
    assert_eq!(
        report[0]["recorded"],
        json!({"state": "low", "free_bytes": 5, "at_ms": 9})
    );
    assert_eq!(report[0]["warn_bytes"], json!(expected_root.warn));
    assert_eq!(report[0]["floor_bytes"], json!(expected_root.floor));
    assert_eq!(report[1]["free_bytes"], json!(null), "unreadable: null");
    assert_eq!(report[1]["total_bytes"], json!(null), "unreadable: null");
    assert_eq!(report[1]["warn_bytes"], json!(20 * GIB));
    assert_eq!(report[1]["floor_bytes"], json!(2 * GIB));
    assert_eq!(report[1]["recorded"], json!(null));
}

#[test]
fn small_480_mib_tmpfs_caps_thresholds_and_recovers_cleanly() {
    let tmp_total = 480 * MIB;
    let effective = THRESHOLDS.effective_for(Some(tmp_total));
    assert_eq!(effective.warn, 96 * MIB);
    assert_eq!(effective.floor, 48 * MIB);
    assert_eq!(recovery_margin_for(Some(tmp_total)), 24 * MIB);

    let tmp = Place {
        label: "tmpdir",
        path: PathBuf::from("/tmp"),
    };
    let healthy = report_place(
        &tmp,
        Some(Space {
            free: 470 * MIB,
            total: tmp_total,
        }),
        THRESHOLDS,
        &json!([]),
    );
    assert_eq!(healthy["free_bytes"], json!(470 * MIB));
    assert_eq!(healthy["total_bytes"], json!(480 * MIB));
    assert_eq!(healthy["warn_bytes"], json!(96 * MIB));
    assert_eq!(healthy["floor_bytes"], json!(48 * MIB));

    let mut monitor = Monitor::with(vec![tmp], THRESHOLDS);
    assert!(
        monitor
            .observe_measured(vec![measured("tmpdir", "/tmp", 470 * MIB, tmp_total)])
            .is_empty(),
        "470 MiB free on a 480 MiB tmpfs must not false-alarm"
    );
    assert!(!monitor.below_floor());

    let low = monitor.observe_measured(vec![measured("tmpdir", "/tmp", 80 * MIB, tmp_total)]);
    assert_eq!(low.len(), 1);
    assert_eq!(low[0]["state"], "low");
    assert_eq!(low[0]["warn_bytes"], json!(96 * MIB));
    assert_eq!(low[0]["floor_bytes"], json!(48 * MIB));
    assert_eq!(low[0]["total_bytes"], json!(480 * MIB));
    assert!(!monitor.below_floor());
    monitor.remember(low[0].clone(), 1, 1);

    assert!(
        monitor
            .observe_measured(vec![measured("tmpdir", "/tmp", 40 * MIB, tmp_total)])
            .is_empty()
    );
    assert!(monitor.below_floor());

    assert!(
        monitor
            .observe_measured(vec![measured("tmpdir", "/tmp", 119 * MIB, tmp_total)])
            .is_empty(),
        "inside the 24 MiB recovery margin above 96 MiB"
    );
    let recovered =
        monitor.observe_measured(vec![measured("tmpdir", "/tmp", 120 * MIB, tmp_total)]);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0]["state"], "recovered");
    assert_eq!(recovered[0]["warn_bytes"], json!(96 * MIB));
    assert_eq!(recovered[0]["floor_bytes"], json!(48 * MIB));
    assert_eq!(recovered[0]["total_bytes"], json!(480 * MIB));
}

#[test]
fn large_500_gib_disk_keeps_configured_thresholds_unchanged() {
    let large_total = 500 * GIB;
    let effective = THRESHOLDS.effective_for(Some(large_total));
    assert_eq!(effective, THRESHOLDS);
    assert_eq!(recovery_margin_for(Some(large_total)), RECOVERY_MARGIN);

    let ws = place("/ws");
    let report = report_place(
        &ws,
        Some(Space {
            free: 300 * GIB,
            total: large_total,
        }),
        THRESHOLDS,
        &json!([]),
    );
    assert_eq!(report["warn_bytes"], json!(20 * GIB));
    assert_eq!(report["floor_bytes"], json!(2 * GIB));
    assert_eq!(report["total_bytes"], json!(500 * GIB));

    let mut monitor = Monitor::with(vec![ws], THRESHOLDS);
    let low = monitor.observe_measured(vec![measured("workspace", "/ws", 19 * GIB, large_total)]);
    assert_eq!(low[0]["state"], "low");
    assert_eq!(low[0]["warn_bytes"], json!(20 * GIB));
    assert_eq!(low[0]["floor_bytes"], json!(2 * GIB));
}

#[test]
fn thin_25_gib_disk_and_tiny_or_disabled_thresholds_behave_safely() {
    assert_eq!(
        THRESHOLDS.effective_for(Some(25 * GIB)),
        Thresholds {
            warn: 5 * GIB,
            floor: 2 * GIB,
        }
    );
    assert_eq!(recovery_margin_for(Some(25 * GIB)), RECOVERY_MARGIN);

    for total in [64 * MIB, 10 * MIB, 2] {
        let eff = THRESHOLDS.effective_for(Some(total));
        let margin = recovery_margin_for(Some(total));
        assert!(eff.floor > 0 && eff.floor <= eff.warn && eff.warn < total);
        assert!(eff.warn.saturating_add(margin) <= total);
    }

    assert_eq!(THRESHOLDS.effective_for(Some(0)), THRESHOLDS);
    assert_eq!(THRESHOLDS.effective_for(None), THRESHOLDS);
    assert_eq!(recovery_margin_for(Some(0)), RECOVERY_MARGIN);
    assert_eq!(recovery_margin_for(None), RECOVERY_MARGIN);

    let zero = Thresholds { warn: 0, floor: 0 };
    assert_eq!(zero.effective_for(Some(480 * MIB)), zero);
}
