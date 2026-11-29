//! The warning threshold and the execution floor ([`Thresholds`]), scaled to
//! a filesystem's capacity, and the recovery margin above the threshold
//! ([`recovery_margin_for`]).

use super::{GIB, MIB, RECOVERY_MARGIN};
use crate::config::env_value;

/// Minimum effective warning threshold on small volumes (64 MiB when the
/// filesystem can hold at least 128 MiB).
const MIN_WARN_BYTES: u64 = 64 * MIB;

/// Minimum effective execution-hold floor on small volumes (16 MiB when the
/// filesystem can hold at least 64 MiB).
const MIN_FLOOR_BYTES: u64 = 16 * MIB;

/// The thresholds, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Thresholds {
    /// Under this a path is recorded `low`.
    pub(crate) warn: u64,
    /// Under this no new execution starts.
    pub(crate) floor: u64,
}

fn cap_to_volume(
    configured: u64,
    total: u64,
    ratio_divisor: u64,
    min_bytes: u64,
    max_share_divisor: u64,
) -> u64 {
    if configured == 0 || total == 0 {
        return configured;
    }
    let proportional = total / ratio_divisor;
    let floor = min_bytes.min((total / max_share_divisor).max(1));
    configured.min(proportional.max(floor))
}

impl Thresholds {
    /// `SPAWN_DISK_WARN_GB` (default 20) and `SPAWN_DISK_FLOOR_GB` (default
    /// 2), whole GiB.
    pub(crate) fn from_env() -> Self {
        let gib = |name: &str, fallback: u64| {
            env_value(name)
                .and_then(|text| text.trim().parse::<u64>().ok())
                .unwrap_or(fallback)
                .saturating_mul(GIB)
        };
        Self {
            warn: gib("SPAWN_DISK_WARN_GB", 20),
            floor: gib("SPAWN_DISK_FLOOR_GB", 2),
        }
    }

    /// Effective thresholds for a filesystem of `total_bytes`: preserves
    /// configured `warn` / `floor` on large volumes (`>= 100 GiB` for the
    /// 20 GiB / 2 GiB defaults) or when `total_bytes` is unknown/zero, and
    /// proportionally caps them on small volumes (`warn <= total / 5`,
    /// `floor <= total / 10`, with guarded minimums that never exceed the
    /// volume or invert `floor <= warn`, and never raise a `0` threshold).
    pub(crate) fn effective_for(self, total_bytes: Option<u64>) -> Self {
        let Some(total) = total_bytes.filter(|&bytes| bytes > 0) else {
            return self;
        };
        Self {
            warn: cap_to_volume(self.warn, total, 5, MIN_WARN_BYTES, 2),
            floor: cap_to_volume(self.floor, total, 10, MIN_FLOOR_BYTES, 4),
        }
    }
}

/// Recovery hysteresis above `warn` for a filesystem of `total_bytes`:
/// [`RECOVERY_MARGIN`] (1 GiB) on volumes `>= 20 GiB` or unknown capacity,
/// scaled to 5% of `total_bytes` (at least 1 byte) on smaller volumes so a
/// small `tmpfs` (e.g., 480 MiB `/tmp`) can always recover cleanly.
pub(crate) fn recovery_margin_for(total_bytes: Option<u64>) -> u64 {
    let Some(total) = total_bytes.filter(|&bytes| bytes > 0) else {
        return RECOVERY_MARGIN;
    };
    (total / 20).clamp(1, RECOVERY_MARGIN)
}
