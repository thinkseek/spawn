//! What the disk looks like now, for a person: the fleet view's places
//! ([`report`], `/api/fleet`'s `health.disk`), and this host's storage
//! tiers ([`Tiers`]: its RAM, its disks and where the heavy paths sit on
//! them) as `spawn storage disks` prints them and `health.storage` carries
//! them.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::gib;
use super::inventory::{Disk, DiskInventory, discover_disks};
use super::place::{Place, places};
use super::placement::{self, HeavyPath, PlacementFinding, findings, heavy_paths};
use super::ram::{HostRam, host_ram};
use super::space::{Space, space};
use super::thresholds::Thresholds;
use crate::config::{Flags, env_value};

/// `spawn storage disks`' usage (`main`'s help tests check it verbatim).
pub(crate) const USAGE: &str = "usage: spawn storage disks [--json]";

/// The size report the fleet view shows: per place (the workspace root of
/// `SPAWN_WORKSPACE_ROOT`, `TMPDIR`, and the root and data disks the loop
/// watches besides them) its free and total space now (`null`
/// when it cannot be read), the effective thresholds for that filesystem's
/// capacity, and the state of its latest `host.disk` record (`null` when none).
pub(crate) fn report(records: &Value) -> Value {
    let root = env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from);
    let mut watched = places(root.as_deref());
    if let Ok(inventory) = discover_disks() {
        let disks = placement::watched(&inventory, &watched, spawn_host::canonical_root);
        watched.extend(disks);
    }
    report_of(&watched, Thresholds::from_env(), records)
}

pub(super) fn report_of(places: &[Place], thresholds: Thresholds, records: &Value) -> Value {
    let places: Vec<Value> = places
        .iter()
        .map(|place| report_place(place, space(&place.path).ok(), thresholds, records))
        .collect();
    Value::Array(places)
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
        .find(|record| record["path"].as_str() == Some(path.as_str()));
    let total = measured.map(|space| space.total);
    let effective = thresholds.effective_for(total);
    json!({
        "label": place.label,
        "path": path,
        "free_bytes": measured.map(|space| space.free),
        "total_bytes": total,
        "warn_bytes": effective.warn,
        "floor_bytes": effective.floor,
        "recorded": recorded.map(|record| json!({
            "state": record["state"],
            "free_bytes": record["free_bytes"],
            "at_ms": record["at_ms"],
        })),
    })
}

/// This host's storage tiers, read at once: its RAM (the L0 tier) and its
/// disks, with where the heavy paths sit on them.
pub(crate) struct Tiers {
    ram: Option<HostRam>,
    /// The inventory and its placement findings, or why the mount table
    /// could not be read.
    disks: Result<(DiskInventory, Vec<PlacementFinding>), String>,
}

impl Tiers {
    /// The tiers now, the heavy paths those of the workspace root `root`.
    pub(crate) fn read(root: Option<&Path>) -> Self {
        Self::of(
            host_ram(),
            discover_disks(),
            &heavy_paths(root),
            spawn_host::canonical_root,
        )
    }

    /// The tiers of `ram` and `disks`, with the findings of `heavy` on them
    /// (`canonical` resolving the paths' links).
    pub(super) fn of(
        ram: Option<HostRam>,
        disks: Result<DiskInventory, String>,
        heavy: &[HeavyPath],
        canonical: impl Fn(&Path) -> PathBuf,
    ) -> Self {
        let disks = disks.map(|inventory| {
            let found = findings(&inventory, ram.as_ref(), heavy, canonical);
            (inventory, found)
        });
        Self { ram, disks }
    }

    /// `{ram, disks, placement}`: `ram` `null` where the host's RAM cannot
    /// be read, `disks` and `placement` `null` where its mount table cannot.
    pub(crate) fn json(&self) -> Value {
        let (disks, placement) = match &self.disks {
            Ok((inventory, found)) => (
                inventory.disks.iter().map(disk_json).collect(),
                found.iter().map(PlacementFinding::json).collect(),
            ),
            Err(_) => (Value::Null, Value::Null),
        };
        json!({
            "ram": self.ram.as_ref().map(ram_json),
            "disks": disks,
            "placement": placement,
        })
    }

    /// One line per disk, one for the RAM and one per finding.
    pub(super) fn text(&self) -> Result<String, String> {
        let (inventory, found) = self.disks.as_ref().map_err(Clone::clone)?;
        let shown: Vec<String> = inventory
            .disks
            .iter()
            .map(|disk| disk.mount_point.display().to_string())
            .collect();
        let width = shown.iter().map(String::len).max().unwrap_or_default();
        let mut lines: Vec<String> = inventory
            .disks
            .iter()
            .zip(&shown)
            .map(|(disk, mount)| disk_line(disk, mount, width))
            .collect();
        lines.push(self.ram.as_ref().map_or_else(
            || "ram: not read".to_string(),
            |ram| {
                format!(
                    "ram: {} available of {}; ephemeral files may take {}",
                    gib(ram.avail_bytes),
                    gib(ram.total_bytes),
                    gib(ram.ephemeral_budget()),
                )
            },
        ));
        if found.is_empty() {
            lines.push("placement: every heavy path is where it belongs".to_string());
        }
        lines.extend(
            found
                .iter()
                .map(|finding| format!("placement: {}", finding.line())),
        );
        Ok(lines.join("\n"))
    }
}

fn disk_line(disk: &Disk, mount: &str, width: usize) -> String {
    let figures = disk.figures;
    format!(
        "{mount:<width$}  {:<6}  {:<5}  {:<14}  {}  {} free of {}, {}% used  {}",
        disk.role.label(),
        disk.fs_type.as_deref().unwrap_or("-"),
        disk.media.label(),
        if disk.read_only { "ro" } else { "rw" },
        gib(figures.avail_bytes),
        gib(figures.total_bytes),
        figures.used_pct(),
        disk.device,
    )
}

fn disk_json(disk: &Disk) -> Value {
    let figures = disk.figures;
    json!({
        "device": disk.device,
        "mount_point": disk.mount_point.display().to_string(),
        "fs_type": disk.fs_type,
        "read_only": disk.read_only,
        "role": disk.role.label(),
        "media": disk.media.label(),
        "total_bytes": figures.total_bytes,
        "used_bytes": figures.used_bytes,
        "avail_bytes": figures.avail_bytes,
        "used_pct": figures.used_pct(),
        "inodes_total": figures.inodes.map(|inodes| inodes.total),
        "inodes_free": figures.inodes.map(|inodes| inodes.free),
    })
}

fn ram_json(ram: &HostRam) -> Value {
    json!({
        "total_bytes": ram.total_bytes,
        "avail_bytes": ram.avail_bytes,
        "swap_total_bytes": ram.swap.map(|swap| swap.total_bytes),
        "swap_free_bytes": ram.swap.map(|swap| swap.free_bytes),
        "ephemeral_ram_budget_bytes": ram.ephemeral_budget(),
    })
}

/// `spawn storage disks [--json]`: this host's disks, its RAM and where the
/// heavy paths sit, now; the heavy paths those of `SPAWN_WORKSPACE_ROOT`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags =
        Flags::parse_with_switches(rest, &["json"]).map_err(|error| format!("{error}\n{USAGE}"))?;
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
