//! The paths the loop reads ([`Place`]), one reading of one ([`Reading`]),
//! and the record a reading makes ([`crossing`]).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::space::space;
use super::thresholds::{Thresholds, recovery_margin_for};
use crate::config::env_value;

/// A path the fleet writes to, and what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) label: &'static str,
    pub(crate) path: PathBuf,
}

/// `TMPDIR`, else `/tmp`: the gate's scratch.
pub(super) fn tmpdir() -> PathBuf {
    env_value("TMPDIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// The workspace root (when there is one) and `TMPDIR` (else `/tmp`).
pub(crate) fn places(root: Option<&Path>) -> Vec<Place> {
    let mut places: Vec<Place> = root
        .map(|root| Place {
            label: "workspace",
            path: root.to_path_buf(),
        })
        .into_iter()
        .collect();
    places.push(Place {
        label: "tmpdir",
        path: tmpdir(),
    });
    places
}

/// One reading of one place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reading {
    pub(crate) place: Place,
    pub(crate) free: u64,
}

/// Internal reading paired with the filesystem's total capacity when known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Measured {
    pub(super) reading: Reading,
    pub(super) total: Option<u64>,
}

/// The free and total space of every place, now; a place that cannot be read
/// is left out and named in the error lines.
pub(super) fn read_measured(places: &[Place]) -> (Vec<Measured>, Vec<String>) {
    let mut readings = Vec::new();
    let mut errors = Vec::new();
    for place in places {
        match space(&place.path) {
            Ok(measured) => readings.push(Measured {
                reading: Reading {
                    place: place.clone(),
                    free: measured.free,
                },
                total: Some(measured.total),
            }),
            Err(error) => errors.push(format!("disk: {error}")),
        }
    }
    (readings, errors)
}

/// The record a reading makes, given whether its path was last recorded
/// low: `low` when it falls under the effective warning threshold, `recovered`
/// when a low path is back [`recovery_margin_for`] above it, else none.
pub(super) fn crossing(
    was_low: bool,
    reading: &Reading,
    total: Option<u64>,
    thresholds: Thresholds,
) -> Option<Value> {
    let effective = thresholds.effective_for(total);
    let margin = recovery_margin_for(total);
    let state = if !was_low && reading.free < effective.warn {
        "low"
    } else if was_low && reading.free >= effective.warn.saturating_add(margin) {
        "recovered"
    } else {
        return None;
    };
    let mut record = json!({
        "type": "host.disk",
        "label": reading.place.label,
        "path": reading.place.path.display().to_string(),
        "state": state,
        "free_bytes": reading.free,
        "warn_bytes": effective.warn,
        "floor_bytes": effective.floor,
    });
    if let Some(total) = total {
        record["total_bytes"] = json!(total);
    }
    Some(record)
}
