//! Host pressure episodes for `GET /api/hardware` (issue #621).
//!
//! The `hardware-sampler` thread, the only observer, advances
//! [`PressureEpisodes`] on each 60-second tick using a closed per-kind state
//! machine (`Pending` -> `Open`) with sustain debouncing and hysteresis:
//!
//! - `cpu`: opens after 3 consecutive ticks `>= 95%` (with `severe_since_ms`
//!   backdated to the first severe tick), stays open while `>= 85%`, and never
//!   alerts on a single-sample burst.
//! - `memory`: opens immediately on `>= 95%` (and pre-tick `GET` emits
//!   `severe_since_ms: null`), opens after 2 consecutive ticks in `90%..95%`,
//!   and stays open while `>= 85%`.
//! - `disk`: opens immediately when any writable non-memory disk is `>= 95%`
//!   (and pre-tick `GET` emits `severe_since_ms: null`), and stays open while
//!   any qualifying disk is `>= 92%`.

use std::collections::BTreeMap;

use serde::Serialize;
use spawn_postgres::{NodeDisk, NodeDiskRole};

/// Memory used share for immediate emergency onset (1 tick, and pre-tick GET).
const EMERGENCY_MEM_USED_PCT: f64 = 95.0;
/// Memory used share for sustained severe onset (2 consecutive ticks).
const SEVERE_MEM_USED_PCT: f64 = 90.0;
/// Memory used share hysteresis floor while an episode is already open.
const CLEAR_MEM_USED_PCT: f64 = 85.0;
const MEM_SUSTAIN_TICKS: u8 = 2;

/// CPU share (busy share, or 1m load over cores) for sustained severe onset
/// (3 consecutive ticks).
const SEVERE_CPU_PCT: f64 = 95.0;
/// CPU share hysteresis floor while an episode is already open.
const CLEAR_CPU_PCT: f64 = 85.0;
const CPU_SUSTAIN_TICKS: u8 = 3;

/// A writable physical disk's used share for immediate severe onset.
const SEVERE_DISK_USED_PCT: u8 = 95;
/// Writable physical disk hysteresis floor while an episode is already open.
const CLEAR_DISK_USED_PCT: u8 = 92;

/// A dimension a node can be under severe pressure on. Closed: a kind no
/// node reading measures has no variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PressureKind {
    Memory,
    Cpu,
    Disk,
}

const ALL_KINDS: [PressureKind; 3] = [PressureKind::Memory, PressureKind::Cpu, PressureKind::Disk];

/// A node's live telemetry reading evaluated for host pressure.
#[derive(Debug, Clone, Copy)]
pub(super) struct PressureReading<'a> {
    pub(super) cpu_pct: Option<f64>,
    pub(super) mem_used_pct: Option<f64>,
    pub(super) disks: &'a [NodeDisk],
}

/// One severe kind as a hardware card shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct PressureEntry {
    pub(super) kind: PressureKind,
    /// When the sampler first saw this episode; `None` before any tick has.
    pub(super) severe_since_ms: Option<i64>,
}

/// Closed per-`(node, kind)` episode lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpisodeState {
    Pending { first_seen_ms: i64, ticks: u8 },
    Open { since_ms: i64 },
}

fn max_writable_disk_used_pct(disks: &[NodeDisk]) -> Option<u8> {
    disks
        .iter()
        .filter(|d| d.role != NodeDiskRole::Memory && !d.read_only)
        .map(|d| d.used_pct)
        .max()
}

fn stays_open(kind: PressureKind, reading: &PressureReading<'_>) -> bool {
    match kind {
        PressureKind::Cpu => reading.cpu_pct.is_some_and(|pct| pct >= CLEAR_CPU_PCT),
        PressureKind::Memory => reading
            .mem_used_pct
            .is_some_and(|pct| pct >= CLEAR_MEM_USED_PCT),
        PressureKind::Disk => {
            max_writable_disk_used_pct(reading.disks).is_some_and(|pct| pct >= CLEAR_DISK_USED_PCT)
        }
    }
}

fn is_immediate_emergency(kind: PressureKind, reading: &PressureReading<'_>) -> bool {
    match kind {
        PressureKind::Cpu => false,
        PressureKind::Memory => reading
            .mem_used_pct
            .is_some_and(|pct| pct >= EMERGENCY_MEM_USED_PCT),
        PressureKind::Disk => {
            max_writable_disk_used_pct(reading.disks).is_some_and(|pct| pct >= SEVERE_DISK_USED_PCT)
        }
    }
}

fn required_onset_ticks(kind: PressureKind, reading: &PressureReading<'_>) -> Option<u8> {
    match kind {
        PressureKind::Cpu => reading
            .cpu_pct
            .is_some_and(|pct| pct >= SEVERE_CPU_PCT)
            .then_some(CPU_SUSTAIN_TICKS),
        PressureKind::Memory => reading.mem_used_pct.and_then(|pct| {
            if pct >= EMERGENCY_MEM_USED_PCT {
                Some(1)
            } else if pct >= SEVERE_MEM_USED_PCT {
                Some(MEM_SUSTAIN_TICKS)
            } else {
                None
            }
        }),
        PressureKind::Disk => max_writable_disk_used_pct(reading.disks)
            .is_some_and(|pct| pct >= SEVERE_DISK_USED_PCT)
            .then_some(1),
    }
}

fn next_episode_state(
    prev: Option<EpisodeState>,
    kind: PressureKind,
    reading: &PressureReading<'_>,
    now_ms: i64,
) -> Option<EpisodeState> {
    match prev {
        Some(EpisodeState::Open { since_ms }) => {
            stays_open(kind, reading).then_some(EpisodeState::Open { since_ms })
        }
        Some(EpisodeState::Pending {
            first_seen_ms,
            ticks,
        }) => {
            let required = required_onset_ticks(kind, reading)?;
            let next_ticks = ticks.saturating_add(1);
            if next_ticks >= required || required == 1 {
                Some(EpisodeState::Open {
                    since_ms: first_seen_ms,
                })
            } else {
                Some(EpisodeState::Pending {
                    first_seen_ms,
                    ticks: next_ticks,
                })
            }
        }
        None => {
            let required = required_onset_ticks(kind, reading)?;
            if required <= 1 {
                Some(EpisodeState::Open { since_ms: now_ms })
            } else {
                Some(EpisodeState::Pending {
                    first_seen_ms: now_ms,
                    ticks: 1,
                })
            }
        }
    }
}

/// Active and pending pressure episodes keyed by `(node, kind)`.
#[derive(Debug, Default)]
pub(super) struct PressureEpisodes {
    states: BTreeMap<(String, PressureKind), EpisodeState>,
}

impl PressureEpisodes {
    /// One sampler tick: advance each observed node's pressure states;
    /// episodes of any node not observed on this tick close.
    pub(super) fn advance<'a>(
        &mut self,
        observed: impl IntoIterator<Item = (&'a str, PressureReading<'a>)>,
        now_ms: i64,
    ) {
        let mut next = BTreeMap::new();
        for (node, reading) in observed {
            for kind in ALL_KINDS {
                let key = (node.to_string(), kind);
                let prev = self.states.get(&key).copied();
                if let Some(state) = next_episode_state(prev, kind, &reading, now_ms) {
                    next.insert(key, state);
                }
            }
        }
        self.states = next;
    }

    /// What a card shows for its current pressure reading.
    pub(super) fn entries(&self, node: &str, reading: &PressureReading<'_>) -> Vec<PressureEntry> {
        ALL_KINDS
            .into_iter()
            .filter_map(|kind| {
                if let Some(EpisodeState::Open { since_ms }) =
                    self.states.get(&(node.to_string(), kind))
                    && stays_open(kind, reading)
                {
                    return Some(PressureEntry {
                        kind,
                        severe_since_ms: Some(*since_ms),
                    });
                }
                is_immediate_emergency(kind, reading).then_some(PressureEntry {
                    kind,
                    severe_since_ms: None,
                })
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

    fn reading(
        cpu_pct: Option<f64>,
        mem_used_pct: Option<f64>,
        disks: &[NodeDisk],
    ) -> PressureReading<'_> {
        PressureReading {
            cpu_pct,
            mem_used_pct,
            disks,
        }
    }

    #[test]
    fn cpu_requires_three_consecutive_ticks_and_applies_hysteresis() {
        let mut episodes = PressureEpisodes::default();
        let high = reading(Some(96.0), None, &[]);
        let hold = reading(Some(86.0), None, &[]);
        let clear = reading(Some(84.9), None, &[]);

        // Pre-tick GET and 1-tick/2-tick bursts do not alert.
        assert!(episodes.entries("n1", &high).is_empty());
        episodes.advance([("n1", high)], 1_000);
        assert!(episodes.entries("n1", &high).is_empty());
        episodes.advance([("n1", high)], 61_000);
        assert!(episodes.entries("n1", &high).is_empty());

        // Dropping below 95% resets the pending streak.
        episodes.advance([("n1", hold)], 121_000);
        assert!(episodes.entries("n1", &high).is_empty());

        // Three consecutive ticks open with severe_since_ms = first tick.
        episodes.advance([("n1", high)], 200_000);
        episodes.advance([("n1", high)], 260_000);
        assert!(episodes.entries("n1", &high).is_empty());
        episodes.advance([("n1", high)], 320_000);
        assert_eq!(
            episodes.entries("n1", &high),
            vec![PressureEntry {
                kind: PressureKind::Cpu,
                severe_since_ms: Some(200_000),
            }]
        );

        // Hysteresis keeps open at 86%, clears at 84.9%.
        episodes.advance([("n1", hold)], 380_000);
        assert_eq!(
            episodes.entries("n1", &hold),
            vec![PressureEntry {
                kind: PressureKind::Cpu,
                severe_since_ms: Some(200_000),
            }]
        );
        assert!(episodes.entries("n1", &clear).is_empty());
        episodes.advance([("n1", clear)], 440_000);
        assert!(episodes.entries("n1", &high).is_empty());
    }

    #[test]
    fn memory_sustained_takes_two_ticks_while_emergency_is_immediate_with_hysteresis() {
        let mut episodes = PressureEpisodes::default();
        let severe = reading(None, Some(91.0), &[]);
        let emergency = reading(None, Some(95.0), &[]);
        let hold = reading(None, Some(86.0), &[]);
        let clear = reading(None, Some(84.9), &[]);

        // 91% does not alert pre-tick or after 1 tick.
        assert!(episodes.entries("n1", &severe).is_empty());
        // 95% alerts immediately pre-tick with severe_since_ms = None.
        assert_eq!(
            episodes.entries("n1", &emergency),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: None,
            }]
        );

        // Sustained 91%: tick 1 pending, tick 2 opens with since = tick 1.
        episodes.advance([("n1", severe)], 1_000);
        assert!(episodes.entries("n1", &severe).is_empty());
        episodes.advance([("n1", severe)], 61_000);
        assert_eq!(
            episodes.entries("n1", &severe),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: Some(1_000),
            }]
        );

        // Hysteresis holds at 86%, clears at 84.9%.
        episodes.advance([("n1", hold)], 121_000);
        assert_eq!(
            episodes.entries("n1", &hold),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: Some(1_000),
            }]
        );
        episodes.advance([("n1", clear)], 181_000);
        assert!(episodes.entries("n1", &severe).is_empty());

        // Emergency 95% opens on 1 tick with since = now_ms.
        episodes.advance([("n1", emergency)], 241_000);
        assert_eq!(
            episodes.entries("n1", &emergency),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: Some(241_000),
            }]
        );

        // Unobserved node loses its episode.
        episodes.advance([("n2", emergency)], 301_000);
        assert_eq!(
            episodes.entries("n1", &emergency),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: None,
            }]
        );
        assert_eq!(
            episodes.entries("n2", &emergency),
            vec![PressureEntry {
                kind: PressureKind::Memory,
                severe_since_ms: Some(301_000),
            }]
        );
    }

    #[test]
    fn disk_alerts_immediately_skips_memory_and_readonly_and_applies_hysteresis() {
        let mut episodes = PressureEpisodes::default();
        let ignored = [
            disk(NodeDiskRole::Memory, false, 100),
            disk(NodeDiskRole::Other, true, 100),
        ];
        let full = [disk(NodeDiskRole::Root, false, 95)];
        let hold = [disk(NodeDiskRole::Root, false, 92)];
        let clear = [disk(NodeDiskRole::Root, false, 91)];

        assert!(
            episodes
                .entries("n1", &reading(None, None, &ignored))
                .is_empty()
        );
        episodes.advance([("n1", reading(None, None, &ignored))], 1_000);
        assert!(
            episodes
                .entries("n1", &reading(None, None, &ignored))
                .is_empty()
        );

        // Pre-tick 95% emits severe_since_ms: None.
        assert_eq!(
            episodes.entries("n1", &reading(None, None, &full)),
            vec![PressureEntry {
                kind: PressureKind::Disk,
                severe_since_ms: None,
            }]
        );
        // Opens on 1 tick.
        episodes.advance([("n1", reading(None, None, &full))], 61_000);
        assert_eq!(
            episodes.entries("n1", &reading(None, None, &full)),
            vec![PressureEntry {
                kind: PressureKind::Disk,
                severe_since_ms: Some(61_000),
            }]
        );
        // Hysteresis stays open at 92%, clears at 91%.
        episodes.advance([("n1", reading(None, None, &hold))], 121_000);
        assert_eq!(
            episodes.entries("n1", &reading(None, None, &hold)),
            vec![PressureEntry {
                kind: PressureKind::Disk,
                severe_since_ms: Some(61_000),
            }]
        );
        episodes.advance([("n1", reading(None, None, &clear))], 181_000);
        assert!(
            episodes
                .entries("n1", &reading(None, None, &hold))
                .is_empty()
        );
    }

    #[test]
    fn entries_serialize_to_the_documented_wire_words() {
        let mut episodes = PressureEpisodes::default();
        let full = [disk(NodeDiskRole::Root, false, 96)];
        let high_cpu = reading(Some(97.0), None, &[]);
        episodes.advance([("n1", high_cpu)], 10_000);
        episodes.advance([("n1", high_cpu)], 70_000);
        episodes.advance([("n1", high_cpu)], 130_000);

        let entries = episodes.entries("n1", &reading(Some(97.0), Some(95.0), &full));
        assert_eq!(
            serde_json::to_value(entries).expect("json"),
            json!([
                { "kind": "memory", "severe_since_ms": null },
                { "kind": "cpu", "severe_since_ms": 10_000 },
                { "kind": "disk", "severe_since_ms": null },
            ])
        );
    }
}
