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
    traffic: Option<NodeTraffic>,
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
        disks: Vec::new(),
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

    #[test]
    fn hardware_extra_applies_host_snapshots_cleanly() {
        let dir = std::env::temp_dir().join(format!("spawn-hwx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("empty.json"), json!({}).to_string()).unwrap();
        let mut cards = Vec::new();
        apply_extra_hosts_dir(&mut cards, &dir, 2_000_000_000_000);
        assert!(cards.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
