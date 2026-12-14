//! Disk room monitor, supervisor escalations, fleet health report, and `spawn storage disks`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::inventory::{
    Disk, DiskInventory, HeavyPath, HostRam, Measured, Place, PlacementFinding, Space, Thresholds,
    crossing, discover_disks, findings, heavy_paths, host_ram, places, read_measured, space,
    watched,
};
use super::{CHECK_EVERY, gib};
use crate::config::{Flags, env_value};
use crate::dispatch::{Escalation, Why};

pub(crate) const USAGE: &str = "usage: spawn storage disks [--json]";
const RECOVERY_NEWS_MS: i64 = 86_400_000;
const UNWATCHED: &str = "unwatched";

// --- Escalations ---

pub(crate) fn escalations(records: &[Value], now_ms: i64) -> Vec<Escalation> {
    records
        .iter()
        .filter_map(|r| {
            let (id, at_ms, free, path) = (
                r["event_id"].as_i64()?,
                r["at_ms"].as_i64()?,
                gib(r["free_bytes"].as_u64()?),
                r["path"].as_str()?,
            );
            let label = r["label"].as_str().unwrap_or("disk");
            let (why, line) = match r["state"].as_str()? {
                "low" => (
                    Why::Disk,
                    format!(
                        "{label} {path} has {free} free, under {} (`SPAWN_DISK_WARN_GB`). Under {} \
no new executions start; free space (old workspaces, build output) or tell the owner.",
                        gib(r["warn_bytes"].as_u64().unwrap_or_default()),
                        gib(r["floor_bytes"].as_u64().unwrap_or_default()),
                    ),
                ),
                "recovered" if r["reason"] == UNWATCHED => return None,
                "recovered" if now_ms - at_ms < RECOVERY_NEWS_MS => (
                    Why::DiskRecovered,
                    format!("{label} {path} has {free} free again"),
                ),
                _ => return None,
            };
            Some(Escalation {
                session_id: "host".to_string(),
                id: format!("disk-{id}"),
                why,
                line,
                since_ms: Some(at_ms),
            })
        })
        .collect()
}

pub(crate) fn gate_room_escalations(records: &[Value]) -> Vec<Escalation> {
    records
        .iter()
        .filter_map(|r| {
            let id = r["event_id"].as_i64()?;
            let mission = r["mission"]
                .as_i64()
                .map_or_else(|| "a mission".to_string(), |m| format!("mission {m}"));
            let check = r["check"].as_str().unwrap_or("disk");
            let text = |k: &str| match &r[k] {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            let (what, advice) = match check {
                "memory" => (
                    format!(
                        "{} MiB of memory available, under SPAWN_GATE_MIN_FREE_MEMORY_MB={}",
                        text("measured"),
                        text("threshold")
                    ),
                    "free memory on this host",
                ),
                "database" => (
                    format!(
                        "the test database{} failed the probe \"{}\": {}",
                        r["server"]
                            .as_str()
                            .map_or_else(String::new, |s| format!(" ({s})")),
                        text("threshold"),
                        text("measured")
                    ),
                    "repair the test database server (its /dev/shm, its connections)",
                ),
                "host scenario slot" => (
                    format!(
                        "a scenario run waited {} for one of SPAWN_GATE_HOST_JOBS={} scenario \
                         slots (other gates on this host were running, or a hand-run gate was \
                         left waiting)",
                        crate::gate::spoken_ms(r["measured"].as_u64().unwrap_or_default()),
                        text("threshold")
                    ),
                    "find what holds the slots (another mission's gate, an owner gate left \
                     waiting in its log) and finish or stop it, or raise SPAWN_GATE_HOST_JOBS if \
                     this host can serve more scenarios",
                ),
                _ => (
                    format!(
                        "{} free in TMPDIR {}, under SPAWN_GATE_MIN_FREE_GB={}",
                        gib(r["free_kb"].as_u64()?.saturating_mul(1024)),
                        r["tmpdir"].as_str()?,
                        r["min_gb"].as_u64().unwrap_or_default()
                    ),
                    "free space there (old gate scratch, build output)",
                ),
            };
            Some(Escalation {
                session_id: "host".to_string(),
                id: format!("gate-room-{id}"),
                why: Why::GateRoom,
                line: format!(
                    "{check} check: the gate of {mission} has had no room to judge for over two \
hours: {what}. Its work waits (no halt counts); {advice} or tell the owner."
                ),
                since_ms: r["at_ms"].as_i64(),
            })
        })
        .collect()
}

// --- Monitor ---

pub(crate) struct Monitor {
    places: Vec<Place>,
    watch: Watch,
    thresholds: Thresholds,
    checked: Option<Instant>,
    records: Option<Vec<Value>>,
    readings: Vec<Measured>,
}

enum Watch {
    Places,
    Disks {
        root: Option<PathBuf>,
        seen: Option<Seen>,
    },
}

struct Seen {
    places: Vec<Place>,
    findings: Vec<PlacementFinding>,
}

impl Monitor {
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

    pub(super) fn watching_disks(mut self, root: Option<&Path>) -> Self {
        self.watch = Watch::Disks {
            root: root.map(Path::to_path_buf),
            seen: None,
        };
        self
    }

    pub(crate) const fn thresholds(&self) -> Thresholds {
        self.thresholds
    }

    pub(crate) fn check(&mut self, store: &PostgresStore) -> Result<Vec<String>, String> {
        if self.checked.is_some_and(|t| t.elapsed() < CHECK_EVERY) {
            return Ok(Vec::new());
        }
        self.checked = Some(Instant::now());
        if self.records.is_none() {
            let recs = store.host_disk().map_err(|e| e.to_string())?;
            self.records = Some(recs.as_array().cloned().unwrap_or_default());
        }
        let mut lines = self.rediscover();
        let (readings, errors) = read_measured(&self.watched());
        lines.extend(errors);
        let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
        let mut records = self.unwatched();
        records.extend(self.observe_measured(readings));
        for rec in records {
            let id = store
                .host_record(&rec)
                .map_err(|e| format!("disk record: {e}"))?;
            let path = rec["path"].as_str().unwrap_or_default();
            lines.push(if rec["reason"] == UNWATCHED {
                format!("disk: {path} is no longer watched: its low record is closed")
            } else {
                format!(
                    "disk: {path} {} {} free",
                    rec["state"].as_str().unwrap_or_default(),
                    gib(rec["free_bytes"].as_u64().unwrap_or_default())
                )
            });
            self.remember(rec, id, now);
        }
        Ok(lines)
    }

    fn rediscover(&mut self) -> Vec<String> {
        let Watch::Disks { root, .. } = &self.watch else {
            return Vec::new();
        };
        let heavy = heavy_paths(root.as_deref());
        match discover_disks() {
            Ok(inv) => self.take(
                &inv,
                host_ram().as_ref(),
                &heavy,
                spawn_host::canonical_root,
            ),
            Err(e) => vec![format!("disk: {e}")],
        }
    }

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
        let before = seen.as_ref().map_or(&[][..], |s| s.findings.as_slice());
        let mut lines: Vec<String> = next
            .findings
            .iter()
            .filter(|f| !before.iter().any(|o| o.same(f)))
            .map(|f| format!("placement: {}", f.line()))
            .collect();
        lines.extend(
            before
                .iter()
                .filter(|o| !next.findings.iter().any(|f| f.same(o)))
                .map(|o| format!("placement: {}", o.over())),
        );
        *seen = Some(next);
        lines
    }

    pub(super) fn watched(&self) -> Vec<Place> {
        let mut all = self.places.clone();
        if let Watch::Disks { seen: Some(s), .. } = &self.watch {
            all.extend(s.places.iter().cloned());
        }
        all
    }

    pub(super) fn observe_measured(&mut self, readings: Vec<Measured>) -> Vec<Value> {
        let records = readings
            .iter()
            .filter_map(|m| {
                crossing(
                    self.was_low(&m.reading.place.path),
                    &m.reading,
                    m.total,
                    self.thresholds,
                )
            })
            .collect();
        self.readings = readings;
        records
    }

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

    pub(crate) fn unwatched(&self) -> Vec<Value> {
        if matches!(self.watch, Watch::Disks { seen: None, .. }) {
            return Vec::new();
        }
        let watched = self.watched();
        self.records
            .iter()
            .flatten()
            .filter(|r| r["state"] == "low")
            .filter(|r| {
                !watched
                    .iter()
                    .any(|p| r["path"].as_str() == Some(p.path.display().to_string().as_str()))
            })
            .map(|r| {
                json!({
                    "type": "host.disk", "label": r["label"], "path": r["path"],
                    "state": "recovered", "reason": UNWATCHED,
                    "free_bytes": r["free_bytes"].as_u64().unwrap_or_default(),
                    "warn_bytes": r["warn_bytes"], "floor_bytes": r["floor_bytes"],
                })
            })
            .collect()
    }

    fn was_low(&self, path: &Path) -> bool {
        let path = path.display().to_string();
        self.records
            .iter()
            .flatten()
            .any(|r| r["path"].as_str() == Some(path.as_str()) && r["state"] == "low")
    }

    pub(crate) fn remember(&mut self, mut record: Value, id: i64, at_ms: i64) {
        record["event_id"] = json!(id);
        record["at_ms"] = json!(at_ms);
        let records = self.records.get_or_insert_with(Vec::new);
        records.retain(|k| k["path"] != record["path"]);
        records.push(record);
    }

    pub(crate) fn below_floor(&self) -> bool {
        self.readings
            .iter()
            .any(|m| m.reading.free < self.thresholds.effective_for(m.total).floor)
    }

    pub(crate) fn escalations(&self, now_ms: i64) -> Vec<Escalation> {
        escalations(self.records.as_deref().unwrap_or_default(), now_ms)
    }

    pub(crate) fn due_in(&self, now_ms: i64) -> Option<i64> {
        self.records
            .iter()
            .flatten()
            .filter(|r| r["state"] == "recovered")
            .filter_map(|r| r["at_ms"].as_i64())
            .map(|at| at.saturating_add(RECOVERY_NEWS_MS).saturating_sub(now_ms))
            .filter(|left| *left > 0)
            .min()
    }
}

// --- Report & CLI ---

pub(crate) fn report(records: &Value) -> Value {
    let root = env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let mut list = places(root.as_deref());
    if let Ok(inv) = discover_disks() {
        list.extend(watched(&inv, &list, spawn_host::canonical_root));
    }
    report_of(&list, Thresholds::from_env(), records)
}

pub(super) fn report_of(places: &[Place], thresholds: Thresholds, records: &Value) -> Value {
    Value::Array(
        places
            .iter()
            .map(|p| report_place(p, space(&p.path).ok(), thresholds, records))
            .collect(),
    )
}

pub(super) fn report_place(
    place: &Place,
    measured: Option<Space>,
    thresholds: Thresholds,
    records: &Value,
) -> Value {
    let path = place.path.display().to_string();
    let recorded = records
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["path"].as_str() == Some(path.as_str()));
    let total = measured.map(|s| s.total);
    let eff = thresholds.effective_for(total);
    json!({
        "label": place.label, "path": path,
        "free_bytes": measured.map(|s| s.free), "total_bytes": total,
        "warn_bytes": eff.warn, "floor_bytes": eff.floor,
        "recorded": recorded.map(|r| json!({
            "state": r["state"], "free_bytes": r["free_bytes"], "at_ms": r["at_ms"],
        })),
    })
}

pub(crate) struct Tiers {
    ram: Option<HostRam>,
    disks: Result<(DiskInventory, Vec<PlacementFinding>), String>,
}

impl Tiers {
    pub(crate) fn read(root: Option<&Path>) -> Self {
        Self::of(
            host_ram(),
            discover_disks(),
            &heavy_paths(root),
            spawn_host::canonical_root,
        )
    }

    pub(super) fn of(
        ram: Option<HostRam>,
        disks: Result<DiskInventory, String>,
        heavy: &[HeavyPath],
        canonical: impl Fn(&Path) -> PathBuf,
    ) -> Self {
        let disks = disks.map(|inv| {
            let found = findings(&inv, ram.as_ref(), heavy, canonical);
            (inv, found)
        });
        Self { ram, disks }
    }

    pub(crate) fn json(&self) -> Value {
        let (disks, placement) = match &self.disks {
            Ok((inv, found)) => (
                inv.disks.iter().map(disk_json).collect(),
                found.iter().map(PlacementFinding::json).collect(),
            ),
            Err(_) => (Value::Null, Value::Null),
        };
        json!({
            "ram": self.ram.as_ref().map(|r| json!({
                "total_bytes": r.total_bytes, "avail_bytes": r.avail_bytes,
                "swap_total_bytes": r.swap.map(|s| s.total_bytes),
                "swap_free_bytes": r.swap.map(|s| s.free_bytes),
                "ephemeral_ram_budget_bytes": r.ephemeral_budget(),
            })),
            "disks": disks, "placement": placement,
        })
    }

    pub(super) fn text(&self) -> Result<String, String> {
        let (inv, found) = self.disks.as_ref().map_err(Clone::clone)?;
        let shown: Vec<String> = inv
            .disks
            .iter()
            .map(|d| d.mount_point.display().to_string())
            .collect();
        let w = shown.iter().map(String::len).max().unwrap_or_default();
        let mut lines: Vec<String> = inv
            .disks
            .iter()
            .zip(&shown)
            .map(|(d, m)| {
                let f = d.figures;
                format!(
                    "{m:<w$}  {:<6}  {:<5}  {:<14}  {}  {} free of {}, {}% used  {}",
                    d.role.label(),
                    d.fs_type.as_deref().unwrap_or("-"),
                    d.media.label(),
                    if d.read_only { "ro" } else { "rw" },
                    gib(f.avail_bytes),
                    gib(f.total_bytes),
                    f.used_pct(),
                    d.device,
                )
            })
            .collect();
        lines.push(self.ram.as_ref().map_or_else(
            || "ram: not read".to_string(),
            |r| {
                format!(
                    "ram: {} available of {}; ephemeral files may take {}",
                    gib(r.avail_bytes),
                    gib(r.total_bytes),
                    gib(r.ephemeral_budget()),
                )
            },
        ));
        if found.is_empty() {
            lines.push("placement: every heavy path is where it belongs".to_string());
        }
        lines.extend(found.iter().map(|f| format!("placement: {}", f.line())));
        Ok(lines.join("\n"))
    }
}

fn disk_json(d: &Disk) -> Value {
    let f = d.figures;
    json!({
        "device": d.device, "mount_point": d.mount_point.display().to_string(),
        "fs_type": d.fs_type, "read_only": d.read_only, "role": d.role.label(),
        "media": d.media.label(), "total_bytes": f.total_bytes, "used_bytes": f.used_bytes,
        "avail_bytes": f.avail_bytes, "used_pct": f.used_pct(),
        "inodes_total": f.inodes.map(|i| i.total), "inodes_free": f.inodes.map(|i| i.free),
    })
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(rest, &["json"]).map_err(|e| format!("{e}\n{USAGE}"))?;
    if let Some(name) = flags.names().next() {
        return Err(format!("unknown flag --{name}\n{USAGE}"));
    }
    let root = env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let tiers = Tiers::read(root.as_deref());
    if flags.switch("json") {
        println!("{}", tiers.json());
    } else {
        println!("{}", tiers.text()?);
    }
    Ok(0)
}
