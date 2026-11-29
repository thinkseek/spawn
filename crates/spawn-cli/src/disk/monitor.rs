//! What the loop knows about disk room ([`Monitor`]): the latest record per
//! path and the latest reading of every place it watches.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::escalate::{RECOVERY_NEWS_MS, UNWATCHED, escalations};
use super::inventory::{DiskInventory, discover_disks};
use super::place::{Measured, Place, crossing, places, read_measured};
use super::placement::{HeavyPath, PlacementFinding, findings, heavy_paths, watched};
use super::ram::{HostRam, host_ram};
use super::thresholds::Thresholds;
use super::{CHECK_EVERY, gib};
use crate::dispatch::Escalation;

/// What the loop knows about disk room: the latest record per path (read
/// back from the log once, then kept as it records) and the latest reading.
pub(crate) struct Monitor {
    places: Vec<Place>,
    watch: Watch,
    thresholds: Thresholds,
    checked: Option<Instant>,
    /// The latest `host.disk` record per path, `None` until read from the log.
    records: Option<Vec<Value>>,
    readings: Vec<Measured>,
}

/// What a monitor reads besides its places.
enum Watch {
    /// Nothing ([`Monitor::with`]).
    Places,
    /// This host's root and data disks, and where the heavy paths of the
    /// workspace root `root` sit ([`Monitor::take`]). `seen` is `None`
    /// until an inventory was read.
    Disks {
        root: Option<PathBuf>,
        seen: Option<Seen>,
    },
}

/// What the latest inventory gave: the disks to watch, the findings.
struct Seen {
    places: Vec<Place>,
    findings: Vec<PlacementFinding>,
}

impl Monitor {
    /// `spawn loop`'s monitor: the workspace root `root`, `TMPDIR`, and this
    /// host's disks.
    pub(crate) fn new(root: Option<&Path>) -> Self {
        Self::with(places(root), Thresholds::from_env()).watching_disks(root)
    }

    pub(crate) fn with(places: Vec<Place>, thresholds: Thresholds) -> Self {
        Self {
            places,
            watch: Watch::Places,
            thresholds,
            checked: None,
            records: None,
            readings: Vec::new(),
        }
    }

    /// This monitor, watching this host's disks too and where the heavy
    /// paths of the workspace root `root` sit.
    pub(super) fn watching_disks(mut self, root: Option<&Path>) -> Self {
        self.watch = Watch::Disks {
            root: root.map(Path::to_path_buf),
            seen: None,
        };
        self
    }

    /// Configured (unscaled) disk thresholds watched by this monitor.
    pub(crate) const fn thresholds(&self) -> Thresholds {
        self.thresholds
    }

    /// Read free space when [`CHECK_EVERY`] has passed, and record each
    /// crossing. Returns lines for the loop's log.
    pub(crate) fn check(&mut self, store: &PostgresStore) -> Result<Vec<String>, String> {
        if self
            .checked
            .is_some_and(|checked| checked.elapsed() < CHECK_EVERY)
        {
            return Ok(Vec::new());
        }
        // A failure below is tried again at the next check, not every pass.
        self.checked = Some(Instant::now());
        if self.records.is_none() {
            let records = store.host_disk().map_err(|error| error.to_string())?;
            self.records = Some(records.as_array().cloned().unwrap_or_default());
        }
        let mut lines = self.rediscover();
        let (readings, errors) = read_measured(&self.watched());
        lines.extend(errors);
        let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
        // A low record of a path no longer watched is closed; one that
        // could not be written is made again at the next check.
        let mut records = self.unwatched();
        records.extend(self.observe_measured(readings));
        for record in records {
            let id = store
                .host_record(&record)
                .map_err(|error| format!("disk record: {error}"))?;
            let path = record["path"].as_str().unwrap_or_default();
            lines.push(if record["reason"] == UNWATCHED {
                format!("disk: {path} is no longer watched: its low record is closed")
            } else {
                format!(
                    "disk: {path} {} {} free",
                    record["state"].as_str().unwrap_or_default(),
                    gib(record["free_bytes"].as_u64().unwrap_or_default())
                )
            });
            self.remember(record, id, now);
        }
        Ok(lines)
    }

    /// Read this host's disks, RAM and heavy paths anew when this monitor
    /// watches disks ([`Monitor::take`]). An inventory that cannot be read
    /// is a line, and the latest one stays.
    fn rediscover(&mut self) -> Vec<String> {
        let Watch::Disks { root, .. } = &self.watch else {
            return Vec::new();
        };
        let heavy = heavy_paths(root.as_deref());
        match discover_disks() {
            Ok(inventory) => self.take(
                &inventory,
                host_ram().as_ref(),
                &heavy,
                spawn_host::canonical_root,
            ),
            Err(error) => vec![format!("disk: {error}")],
        }
    }

    /// Take `inventory` as this host's disks now, with its `ram` and the
    /// `heavy` paths (`canonical` resolving their links): the root and data
    /// disks that hold no place of this monitor are watched from now on,
    /// and the placement findings kept. Returns the lines for the log: a
    /// finding when it appears, and when it is over.
    pub(super) fn take(
        &mut self,
        inventory: &DiskInventory,
        ram: Option<&HostRam>,
        heavy: &[HeavyPath],
        canonical: impl Fn(&Path) -> PathBuf,
    ) -> Vec<String> {
        let Watch::Disks { seen, .. } = &mut self.watch else {
            return Vec::new();
        };
        let next = Seen {
            places: watched(inventory, &self.places, &canonical),
            findings: findings(inventory, ram, heavy, &canonical),
        };
        let before = seen
            .as_ref()
            .map_or(&[][..], |seen| seen.findings.as_slice());
        let mut lines: Vec<String> = next
            .findings
            .iter()
            .filter(|finding| !before.iter().any(|old| old.same(finding)))
            .map(|finding| format!("placement: {}", finding.line()))
            .collect();
        lines.extend(
            before
                .iter()
                .filter(|old| !next.findings.iter().any(|finding| finding.same(old)))
                .map(|old| format!("placement: {}", old.over())),
        );
        *seen = Some(next);
        lines
    }

    /// Every place this monitor reads: its places, and the disks the latest
    /// inventory gave.
    pub(super) fn watched(&self) -> Vec<Place> {
        let mut all = self.places.clone();
        if let Watch::Disks {
            seen: Some(seen), ..
        } = &self.watch
        {
            all.extend(seen.places.iter().cloned());
        }
        all
    }

    /// Take `readings` as the latest and return the records they make.
    pub(super) fn observe_measured(&mut self, readings: Vec<Measured>) -> Vec<Value> {
        let records: Vec<Value> = readings
            .iter()
            .filter_map(|measured| {
                crossing(
                    self.was_low(&measured.reading.place.path),
                    &measured.reading,
                    measured.total,
                    self.thresholds,
                )
            })
            .collect();
        self.readings = readings;
        records
    }

    /// Take `readings` without capacity metadata as the latest and return the
    /// records they make.
    #[cfg(test)]
    pub(crate) fn observe(&mut self, readings: Vec<super::Reading>) -> Vec<Value> {
        self.observe_measured(
            readings
                .into_iter()
                .map(|reading| Measured {
                    reading,
                    total: None,
                })
                .collect(),
        )
    }

    /// The records that close the `low` records of paths this loop does not
    /// watch (the workspace root or `TMPDIR` changed since, or a disk went):
    /// no reading of such a path is ever taken again, so nothing else would
    /// replace its `low` record and its item would stand forever. Each is a
    /// `recovered` record with `reason` [`UNWATCHED`] and the old record's
    /// numbers, which nothing read anew. Once written and remembered, none
    /// is made again. While this monitor watches disks and has read no
    /// inventory yet, which paths it watches is not known: none is closed.
    pub(crate) fn unwatched(&self) -> Vec<Value> {
        if matches!(self.watch, Watch::Disks { seen: None, .. }) {
            return Vec::new();
        }
        let watched = self.watched();
        self.records
            .iter()
            .flatten()
            .filter(|record| record["state"] == "low")
            .filter(|record| {
                !watched.iter().any(|place| {
                    record["path"].as_str() == Some(place.path.display().to_string().as_str())
                })
            })
            .map(|record| {
                json!({
                    "type": "host.disk",
                    "label": record["label"],
                    "path": record["path"],
                    "state": "recovered",
                    "reason": UNWATCHED,
                    "free_bytes": record["free_bytes"].as_u64().unwrap_or_default(),
                    "warn_bytes": record["warn_bytes"],
                    "floor_bytes": record["floor_bytes"],
                })
            })
            .collect()
    }

    /// Whether the latest record of `path` says it is low.
    fn was_low(&self, path: &Path) -> bool {
        let path = path.display().to_string();
        self.records.iter().flatten().any(|record| {
            record["path"].as_str() == Some(path.as_str()) && record["state"] == "low"
        })
    }

    /// Keep `record`, written as event `id` at `at_ms`, as its path's latest.
    pub(crate) fn remember(&mut self, record: Value, id: i64, at_ms: i64) {
        let mut record = record;
        record["event_id"] = json!(id);
        record["at_ms"] = json!(at_ms);
        let records = self.records.get_or_insert_with(Vec::new);
        records.retain(|kept| kept["path"] != record["path"]);
        records.push(record);
    }

    /// Whether any place was under its effective floor at the latest reading:
    /// no new execution starts.
    pub(crate) fn below_floor(&self) -> bool {
        self.readings.iter().any(|measured| {
            measured.reading.free < self.thresholds.effective_for(measured.total).floor
        })
    }

    /// The digest items for the latest records.
    pub(crate) fn escalations(&self, now_ms: i64) -> Vec<Escalation> {
        escalations(self.records.as_deref().unwrap_or_default(), now_ms)
    }

    /// How long until these items change with no new record: a `recovered`
    /// one is news for [`RECOVERY_NEWS_MS`] from its record, and stops being
    /// an item then ([`escalations`]). A `low` one holds until its path
    /// recovers, which writes a record. `None` when nothing here waits on a
    /// clock.
    pub(crate) fn due_in(&self, now_ms: i64) -> Option<i64> {
        self.records
            .iter()
            .flatten()
            .filter(|record| record["state"] == "recovered")
            .filter_map(|record| record["at_ms"].as_i64())
            .map(|at| at.saturating_add(RECOVERY_NEWS_MS).saturating_sub(now_ms))
            .filter(|left| *left > 0)
            .min()
    }
}
