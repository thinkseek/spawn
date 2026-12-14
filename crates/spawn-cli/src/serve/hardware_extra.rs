//! Extra hardware cards from snapshot files: hosts that do not run
//! `spawn-node` (relays) and monthly network traffic for any host.
//!
//! An operator-side job writes one small JSON file per host (about every
//! five minutes) into the directory named by `SPAWN_HARDWARE_EXTRA_DIR`.
//! A file naming a card `/api/hardware` already shows only attaches its
//! traffic; any other file becomes a `relay` card that is never
//! schedulable. Unset, the directory changes nothing.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_postgres::{NodeDisk, NodeDiskRole};

use super::hardware::{NodeHardwareCard, compute_cpu_pct, compute_mem_usage};
use crate::nodes::availability::NodeAvailability;

pub(super) const EXTRA_DIR_ENV: &str = "SPAWN_HARDWARE_EXTRA_DIR";
pub(super) const RELAY_KIND: &str = "relay";
/// A relay snapshot older than this shows the card as lost.
pub(super) const RELAY_STALE_MS: i64 = 15 * 60_000;
/// Traffic older than this is not attached to an existing card.
const EXISTING_TRAFFIC_MAX_AGE_MS: i64 = 24 * 3_600_000;
const MAX_EXTRA_FILES: usize = 32;
const MAX_EXTRA_FILE_BYTES: u64 = 16 * 1024;
const MAX_EXTRA_DISKS: usize = 16;
const MAX_MOUNT_POINT_CHARS: usize = 256;
const MAX_FS_TYPE_CHARS: usize = 32;

/// How a monthly cap bounds a host's traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TrafficCapKind {
    /// Traffic stops (or costs) past the cap.
    Hard,
    /// The cap is a free allowance; past it is billed.
    Free,
}

/// A host's network traffic in one calendar month.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct NodeTraffic {
    pub(super) month: String,
    pub(super) tx_bytes: u64,
    #[serde(default)]
    pub(super) rx_bytes: Option<u64>,
    #[serde(default)]
    pub(super) cap_bytes: Option<u64>,
    #[serde(default)]
    pub(super) cap_kind: Option<TrafficCapKind>,
    #[serde(default)]
    pub(super) est_usd: Option<f64>,
    #[serde(default)]
    pub(super) tier: Option<String>,
    #[serde(default)]
    pub(super) tripped: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ExtraHostDisk {
    mount_point: String,
    #[serde(default)]
    fs_type: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    read_only: bool,
    total_bytes: u64,
    avail_bytes: u64,
    #[serde(default)]
    used_pct: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ExtraHostSnapshot {
    name: String,
    at_ms: i64,
    arch: Option<String>,
    os: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    cores: Option<u64>,
    load1: Option<f64>,
    cpu_pct: Option<f64>,
    mem_total_bytes: Option<u64>,
    mem_available_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    disk_free_bytes: Option<u64>,
    #[serde(default)]
    disks: Vec<ExtraHostDisk>,
    traffic: Option<NodeTraffic>,
}

fn ceil_used_pct(total: u64, avail: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    let used = u128::from(total.saturating_sub(avail));
    let pct = (used * 100).div_ceil(u128::from(total)).min(100);
    u8::try_from(pct).unwrap_or(100)
}

fn parse_disk_role(raw: Option<&str>) -> NodeDiskRole {
    match raw.map(str::trim) {
        Some("root") => NodeDiskRole::Root,
        Some("data") => NodeDiskRole::Data,
        Some("memory") => NodeDiskRole::Memory,
        _ => NodeDiskRole::Other,
    }
}

fn sanitize_disks(
    raw: Vec<ExtraHostDisk>,
    disk_total_bytes: Option<u64>,
    disk_free_bytes: Option<u64>,
) -> Vec<NodeDisk> {
    let mut disks: Vec<NodeDisk> = raw
        .into_iter()
        .filter_map(|d| {
            let mount_point = d.mount_point.trim().to_string();
            if mount_point.is_empty()
                || mount_point.chars().count() > MAX_MOUNT_POINT_CHARS
                || mount_point.chars().any(char::is_control)
                || d.total_bytes == 0
            {
                return None;
            }
            let avail_bytes = d.avail_bytes.min(d.total_bytes);
            let used_pct = d.used_pct.map_or_else(
                || ceil_used_pct(d.total_bytes, avail_bytes),
                |pct| u8::try_from(pct.min(100)).unwrap_or(100),
            );
            let fs_type: String = d.fs_type.trim().chars().take(MAX_FS_TYPE_CHARS).collect();
            Some(NodeDisk {
                mount_point,
                fs_type: if fs_type.is_empty() {
                    "unknown".to_string()
                } else {
                    fs_type
                },
                role: parse_disk_role(d.role.as_deref()),
                read_only: d.read_only,
                total_bytes: d.total_bytes,
                avail_bytes,
                used_pct,
            })
        })
        .take(MAX_EXTRA_DISKS)
        .collect();

    if disks.is_empty()
        && let (Some(total_bytes), Some(free_bytes)) =
            (disk_total_bytes.filter(|t| *t > 0), disk_free_bytes)
    {
        let avail_bytes = free_bytes.min(total_bytes);
        disks.push(NodeDisk {
            mount_point: "/".to_string(),
            fs_type: "unknown".to_string(),
            role: NodeDiskRole::Root,
            read_only: false,
            total_bytes,
            avail_bytes,
            used_pct: ceil_used_pct(total_bytes, avail_bytes),
        });
    }
    disks
}

/// Traffic fit to show, or `None` without a month.
fn sanitize_traffic(mut t: NodeTraffic) -> Option<NodeTraffic> {
    t.month = t.month.trim().to_string();
    if t.month.is_empty() || t.month.chars().count() > 16 {
        return None;
    }
    t.cap_bytes = t.cap_bytes.filter(|c| *c > 0);
    if t.cap_bytes.is_none() {
        t.cap_kind = None;
    }
    t.est_usd = t.est_usd.filter(|u| u.is_finite() && *u >= 0.0);
    t.tier = t
        .tier
        .map(|s| s.trim().chars().take(32).collect::<String>())
        .filter(|s| !s.is_empty());
    Some(t)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Applies the snapshots in `SPAWN_HARDWARE_EXTRA_DIR`; unset, nothing.
pub(super) fn apply_extra_hosts_from_env(cards: &mut Vec<NodeHardwareCard>, now_ms: i64) {
    let Some(dir) = crate::config::process_var_os(EXTRA_DIR_ENV).filter(|d| !d.is_empty()) else {
        return;
    };
    apply_extra_hosts_dir(cards, Path::new(&dir), now_ms);
}

/// Applies each readable snapshot file in `dir`; a bad file is skipped.
pub(super) fn apply_extra_hosts_dir(cards: &mut Vec<NodeHardwareCard>, dir: &Path, now_ms: i64) {
    for path in snapshot_paths(dir) {
        if let Some(snap) = read_snapshot(&path) {
            apply_snapshot(cards, snap, now_ms);
        }
    }
}

/// The candidate `.json` files, sorted, at most [`MAX_EXTRA_FILES`].
fn snapshot_paths(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|x| x == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    paths.sort();
    paths.truncate(MAX_EXTRA_FILES);
    paths
}

/// A regular file (never a symlink) within the size cap, parsed.
fn read_snapshot(path: &Path) -> Option<ExtraHostSnapshot> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_EXTRA_FILE_BYTES {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn apply_snapshot(cards: &mut Vec<NodeHardwareCard>, snap: ExtraHostSnapshot, now_ms: i64) {
    let name = snap.name.trim().to_string();
    if !valid_name(&name) {
        return;
    }
    let age_ms = now_ms.saturating_sub(snap.at_ms);
    if let Some(card) = cards.iter_mut().find(|c| c.name == name) {
        if snap.at_ms > 0
            && age_ms <= EXISTING_TRAFFIC_MAX_AGE_MS
            && let Some(t) = snap.traffic.and_then(sanitize_traffic)
        {
            card.traffic = Some(t);
        }
        return;
    }
    let traffic = snap.traffic.and_then(sanitize_traffic);
    let lost = snap.at_ms <= 0 || age_ms > RELAY_STALE_MS;
    let state = if lost {
        "lost"
    } else if traffic.as_ref().and_then(|t| t.tripped) == Some(true) {
        "degraded"
    } else {
        "live"
    };
    let cpu_pct = snap
        .cpu_pct
        .filter(|p| p.is_finite() && *p >= 0.0)
        .or_else(|| compute_cpu_pct(snap.load1, snap.cores));
    let (mem_used_bytes, mem_used_pct) =
        compute_mem_usage(snap.mem_total_bytes, snap.mem_available_bytes);
    let disks = sanitize_disks(snap.disks, snap.disk_total_bytes, snap.disk_free_bytes);
    cards.push(NodeHardwareCard {
        name,
        kind: RELAY_KIND,
        state: state.to_string(),
        schedulable: Some(false),
        availability: NodeAvailability::AlwaysOn,
        arch: snap.arch,
        os: snap.os,
        labels: snap.labels,
        cores: snap.cores,
        load1: snap.load1,
        cpu_pct,
        mem_total_bytes: snap.mem_total_bytes,
        mem_available_bytes: snap.mem_available_bytes,
        mem_used_bytes,
        mem_used_pct,
        disk_total_bytes: snap.disk_total_bytes,
        disk_free_bytes: snap.disk_free_bytes,
        disks,
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        gpu: Value::Null,
        power: Value::Null,
        build_sha: None,
        node_version: None,
        last_seen_ms: (snap.at_ms > 0).then_some(snap.at_ms),
        rollout: Value::Null,
        traffic,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 2_000_000_000_000;

    fn with_extra_dir(tag: &str, filename: &str, snap: &Value) -> Vec<NodeHardwareCard> {
        let dir = std::env::temp_dir().join(format!(
            "spawn-hwx-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(filename), snap.to_string()).unwrap();
        let mut cards = Vec::new();
        apply_extra_hosts_dir(&mut cards, &dir, NOW);
        let _ = fs::remove_dir_all(&dir);
        cards
    }

    fn relay_snap(name: &str, at_ms: i64) -> Value {
        json!({
            "name": name,
            "at_ms": at_ms,
            "arch": "x86_64",
            "os": "linux",
            "cores": 1,
            "cpu_pct": 12.0,
            "mem_total_bytes": 1000,
            "mem_available_bytes": 500,
        })
    }

    #[test]
    fn hardware_extra_applies_host_snapshots_cleanly() {
        assert!(with_extra_dir("empty", "empty.json", &json!({})).is_empty());
    }

    #[test]
    fn explicit_disks_are_parsed_sanitized_and_capped() {
        let mut snap = relay_snap("vultr", NOW - 30_000);
        let mut disk_entries = vec![
            json!({
                "mount_point": " / ",
                "fs_type": "ext4",
                "role": "root",
                "read_only": false,
                "total_bytes": 1000,
                "avail_bytes": 1500, // clamped to 1000
                "used_pct": 140      // clamped to 100
            }),
            json!({
                "mount_point": "/data",
                "fs_type": "xfs",
                "role": "data",
                "read_only": false,
                "total_bytes": 2000,
                "avail_bytes": 500,
                "used_pct": 75
            }),
            json!({
                "mount_point": "/dev/shm",
                "fs_type": "tmpfs",
                "role": "memory",
                "read_only": false,
                "total_bytes": 1000,
                "avail_bytes": 1000,
                "used_pct": 0
            }),
            json!({
                "mount_point": "/mnt/ro",
                "fs_type": "",
                "role": "bogus",
                "read_only": true,
                "total_bytes": 500,
                "avail_bytes": 250,
                "used_pct": 50
            }),
        ];
        // Add extra valid entries so total exceeds MAX_EXTRA_DISKS (16).
        for i in 0..20 {
            disk_entries.push(json!({
                "mount_point": format!("/extra/{i}"),
                "fs_type": "ext4",
                "total_bytes": 100,
                "avail_bytes": 50,
                "used_pct": 50
            }));
        }
        snap["disks"] = Value::Array(disk_entries);

        let cards = with_extra_dir("disks-explicit", "vultr.json", &snap);
        assert_eq!(cards.len(), 1);
        let disks = &cards[0].disks;
        assert_eq!(disks.len(), MAX_EXTRA_DISKS);
        assert_eq!(
            disks[0],
            NodeDisk {
                mount_point: "/".into(),
                fs_type: "ext4".into(),
                role: NodeDiskRole::Root,
                read_only: false,
                total_bytes: 1000,
                avail_bytes: 1000,
                used_pct: 100,
            }
        );
        assert_eq!(disks[1].role, NodeDiskRole::Data);
        assert_eq!(disks[2].role, NodeDiskRole::Memory);
        assert_eq!(disks[3].role, NodeDiskRole::Other);
        assert_eq!(disks[3].fs_type, "unknown");
        assert!(disks[3].read_only);
    }

    #[test]
    fn fallback_root_disk_synthesized_from_disk_totals_with_ceil_pct() {
        let mut snap = relay_snap("tx", NOW - 30_000);
        snap["disk_total_bytes"] = json!(1000);
        snap["disk_free_bytes"] = json!(59); // used = 941 -> ceil(94.1) = 95%

        let cards = with_extra_dir("disks-fallback", "tx.json", &snap);
        assert_eq!(cards.len(), 1);
        assert_eq!(
            cards[0].disks,
            vec![NodeDisk {
                mount_point: "/".into(),
                fs_type: "unknown".into(),
                role: NodeDiskRole::Root,
                read_only: false,
                total_bytes: 1000,
                avail_bytes: 59,
                used_pct: 95,
            }]
        );
    }

    #[test]
    fn invalid_disks_are_rejected_and_zero_total_prevents_fallback() {
        let mut snap = relay_snap("gcp-hk", NOW - 30_000);
        snap["disk_total_bytes"] = json!(0);
        snap["disk_free_bytes"] = json!(0);
        snap["disks"] = json!([
            {
                "mount_point": "   ",
                "fs_type": "ext4",
                "role": "root",
                "total_bytes": 1000,
                "avail_bytes": 500,
                "used_pct": 50
            },
            {
                "mount_point": format!("/{}", "a".repeat(MAX_MOUNT_POINT_CHARS)),
                "fs_type": "ext4",
                "role": "data",
                "total_bytes": 1000,
                "avail_bytes": 500,
                "used_pct": 50
            },
            {
                "mount_point": "/zero",
                "fs_type": "ext4",
                "role": "data",
                "total_bytes": 0,
                "avail_bytes": 0,
                "used_pct": 0
            }
        ]);

        let cards = with_extra_dir("disks-invalid", "gcp-hk.json", &snap);
        assert_eq!(cards.len(), 1);
        assert!(cards[0].disks.is_empty());
    }
}
