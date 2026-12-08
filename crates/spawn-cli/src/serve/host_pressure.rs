//! Host pressure episodes for `GET /api/hardware` (issue #621).
//!
//! A node is under severe pressure on a kind while its live reading crosses
//! that kind's line. The `hardware-sampler` thread, the only observer,
//! advances [`PressureEpisodes`] each tick: a kind keeps the time it was
//! first seen severe (`severe_since_ms`) while it stays severe, loses it the
//! tick it clears, and a relapse starts a new episode with a new time. A
//! `GET` only reads: a kind severe now that no tick has seen yet answers
//! `severe_since_ms: null` (the page then offers only timed mutes).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use spawn_postgres::{NodeDisk, NodeDiskRole};

/// Memory used share at or over which memory pressure is severe.
const SEVERE_MEM_USED_PCT: f64 = 90.0;
/// CPU share (busy share, or 1m load over cores) at or over which CPU
/// pressure is severe.
const SEVERE_CPU_PCT: f64 = 95.0;
/// A writable physical disk's used share at or over which disk pressure is
/// severe.
const SEVERE_DISK_USED_PCT: u8 = 95;

/// A dimension a node can be under severe pressure on. Closed: a kind no
/// node reading measures has no variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PressureKind {
    Memory,
    Cpu,
    Disk,
}

/// The kinds a live reading puts under severe pressure.
pub(super) fn severe_kinds(
    cpu_pct: Option<f64>,
    mem_used_pct: Option<f64>,
    disks: &[NodeDisk],
) -> BTreeSet<PressureKind> {
    let mut kinds = BTreeSet::new();
    if mem_used_pct.is_some_and(|pct| pct >= SEVERE_MEM_USED_PCT) {
        kinds.insert(PressureKind::Memory);
    }
    if cpu_pct.is_some_and(|pct| pct >= SEVERE_CPU_PCT) {
        kinds.insert(PressureKind::Cpu);
    }
    if disks.iter().any(|d| {
        d.role != NodeDiskRole::Memory && !d.read_only && d.used_pct >= SEVERE_DISK_USED_PCT
    }) {
        kinds.insert(PressureKind::Disk);
    }
    kinds
}

/// One severe kind as a hardware card shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct PressureEntry {
    pub(super) kind: PressureKind,
    /// When the sampler first saw this episode; `None` before any tick has.
    pub(super) severe_since_ms: Option<i64>,
}

/// The open episodes: `(node, kind)` to the time first seen severe.
#[derive(Debug, Default)]
pub(super) struct PressureEpisodes {
    open: BTreeMap<(String, PressureKind), i64>,
}

impl PressureEpisodes {
    /// One sampler tick: every observed node's severe kinds keep their
    /// episode's start or open one at `now_ms`; everything else closes,
    /// including the episodes of a node this tick did not observe.
    pub(super) fn advance<'a>(
        &mut self,
        observed: impl IntoIterator<Item = (&'a str, BTreeSet<PressureKind>)>,
        now_ms: i64,
    ) {
        let mut next = BTreeMap::new();
        for (node, kinds) in observed {
            for kind in kinds {
                let key = (node.to_string(), kind);
                let since = self.open.get(&key).copied().unwrap_or(now_ms);
                next.insert(key, since);
            }
        }
        self.open = next;
    }

    /// What a card shows for its current severe kinds.
    pub(super) fn entries(&self, node: &str, kinds: &BTreeSet<PressureKind>) -> Vec<PressureEntry> {
        kinds
            .iter()
            .map(|&kind| PressureEntry {
                kind,
                severe_since_ms: self.open.get(&(node.to_string(), kind)).copied(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn disk(role: NodeDiskRole, read_only: bool, used_pct: u8) -> NodeDisk {
        NodeDisk {
            mount_point: "/data".into(),
            fs_type: "ext4".into(),
            role,
            read_only,
            total_bytes: 100,
            avail_bytes: u64::from(100 - used_pct),
            used_pct,
        }
    }

    #[test]
    fn severe_kinds_follow_each_line_and_skip_memory_and_read_only_disks() {
        assert!(severe_kinds(None, None, &[]).is_empty());
        assert!(
            severe_kinds(
                Some(94.9),
                Some(89.9),
                &[disk(NodeDiskRole::Data, false, 94)]
            )
            .is_empty()
        );
        let all = severe_kinds(
            Some(95.0),
            Some(90.0),
            &[disk(NodeDiskRole::Root, false, 95)],
        );
        assert_eq!(
            all.into_iter().collect::<Vec<_>>(),
            vec![PressureKind::Memory, PressureKind::Cpu, PressureKind::Disk]
        );
        let ignored = [
            disk(NodeDiskRole::Memory, false, 100),
            disk(NodeDiskRole::Other, true, 100),
        ];
        assert!(severe_kinds(None, None, &ignored).is_empty());
    }

    #[test]
    fn an_episode_keeps_its_start_until_it_clears_and_a_relapse_starts_anew() {
        let mem = BTreeSet::from([PressureKind::Memory]);
        let mut episodes = PressureEpisodes::default();
        assert_eq!(
            episodes.entries("n1", &mem),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: None
            }],
            "severe before any tick has an unknown start"
        );
        episodes.advance([("n1", mem.clone())], 1_000);
        episodes.advance([("n1", mem.clone())], 61_000);
        assert_eq!(episodes.entries("n1", &mem)[0].severe_since_ms, Some(1_000));

        episodes.advance([("n1", BTreeSet::new())], 121_000);
        assert_eq!(episodes.entries("n1", &mem)[0].severe_since_ms, None);
        episodes.advance([("n1", mem.clone())], 181_000);
        assert_eq!(
            episodes.entries("n1", &mem)[0].severe_since_ms,
            Some(181_000)
        );

        // A node the tick did not observe loses its episode.
        episodes.advance([("n2", mem.clone())], 241_000);
        assert_eq!(episodes.entries("n1", &mem)[0].severe_since_ms, None);
        assert_eq!(
            episodes.entries("n2", &mem)[0].severe_since_ms,
            Some(241_000)
        );
    }

    #[test]
    fn entries_serialize_to_the_documented_wire_words() {
        let entries = PressureEpisodes::default().entries(
            "n1",
            &BTreeSet::from([PressureKind::Cpu, PressureKind::Disk]),
        );
        assert_eq!(
            serde_json::to_value(entries).expect("json"),
            json!([
                { "kind": "cpu", "severe_since_ms": null },
                { "kind": "disk", "severe_since_ms": null },
            ])
        );
    }
}
