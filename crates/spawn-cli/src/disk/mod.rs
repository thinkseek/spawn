//! Disk room on this host, watched by `spawn loop` (docs/storage.md, "Disk
//! room").
//!
//! Once a minute the loop reads the free space of the workspace root, of
//! `TMPDIR` (the gate's scratch), and of this host's root disk and every
//! data disk that holds neither ([`placement::watched`]): the mount table is
//! read anew each time ([`DiskInventory`]), pseudo filesystems left out and
//! each filesystem once, so `/` running out is seen before `ENOSPC` even
//! when the workspace lives on a data disk. A path whose free space falls under
//! `SPAWN_DISK_WARN_GB` (default 20 GiB) is recorded once as a `host.disk`
//! record with state `low`, and once more as `recovered` when it is back
//! [`RECOVERY_MARGIN`] above that, so a path hovering at the threshold does
//! not flap. The latest record per path is read back from the log on start,
//! so a restart records nothing twice. A path the loop no longer watches
//! (the root or `TMPDIR` changed, a disk was unmounted) is never read again:
//! a `low` record it left is closed at the first check with a `recovered`
//! record whose `reason` is `unwatched` ([`Monitor::unwatched`]), which is
//! no news. The supervisor's digest carries each
//! path's latest record once ([`escalations`]): a `low` one is a condition
//! ([`Why::Disk`]) that holds until a `recovered` record replaces it, told
//! or not; a `recovered` one is news ([`Why::DiskRecovered`]) for a day, and
//! told, it is done. The fleet view's health shows the records and the free
//! space now.
//!
//! Under `SPAWN_DISK_FLOOR_GB` (default 2 GiB) on any of the paths, the loop
//! starts no new executions: the dispatcher's `start` and `resume` orders
//! are held (they are decided again on every pass, so nothing is lost) and
//! residents are not revived. Running executions continue, and the
//! supervisor is still kept alive, so someone can act on the warning.
//!
//! Where the fleet's heavy paths sit is judged on the same reading
//! ([`placement::findings`]): one on the root disk while a writable data
//! disk is substantially roomier, an ephemeral one on a disk while the
//! host's RAM, the L0 tier ([`ram`]), sits idle. The loop logs a finding
//! when it appears and when it is over; `spawn storage disks` and
//! `/api/fleet`'s `health.storage` show the tiers now ([`Tiers`]).
//!
//! [`DiskInventory`]: inventory::DiskInventory
//! [`Why::Disk`]: crate::dispatch::Why::Disk
//! [`Why::DiskRecovered`]: crate::dispatch::Why::DiskRecovered

use std::time::Duration;

use spawn_core::command::CommandAction;

use crate::dispatch::Order;

mod escalate;
mod inventory;
mod monitor;
mod mounts;
mod place;
mod placement;
mod ram;
mod report;
mod space;
mod thresholds;

#[cfg(test)]
mod tests;

pub(crate) use escalate::{escalations, gate_room_escalations};
pub(crate) use inventory::{MountRole, discover_disks};
pub(crate) use monitor::Monitor;
pub(crate) use place::{Place, Reading};
pub(crate) use ram::meminfo_bytes;
pub(crate) use report::{Tiers, USAGE, command, report};
pub(crate) use space::{free_bytes, space};
pub(crate) use thresholds::Thresholds;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// How often the loop reads free space.
pub(crate) const CHECK_EVERY: Duration = Duration::from_mins(1);

/// How far above the warning threshold a low path must come back before it
/// is recorded as recovered.
pub(crate) const RECOVERY_MARGIN: u64 = GIB;

/// Bytes as GiB with one decimal.
pub(crate) fn gib(bytes: u64) -> String {
    // Display only: the precision lost converting to f64 is far below 0.1 GiB.
    #[allow(clippy::cast_precision_loss)]
    let value = bytes as f64 / GIB as f64;
    format!("{value:.1} GiB")
}

/// Keep `orders` that start no new execution; return how many were held.
pub(crate) fn hold_new_executions(orders: &mut Vec<Order>) -> usize {
    let before = orders.len();
    orders.retain(|order| {
        !matches!(
            order.action,
            CommandAction::Start { .. } | CommandAction::Resume { .. }
        )
    });
    before - orders.len()
}

/// What `program` prints when it succeeds: `df`, `sysctl` and `vm_stat`,
/// where no file holds the mount table or the RAM (macOS).
fn printed(program: &str, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    if !output.status.success() {
        return Err(format!("{program}: {}", output.status));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("{program}: {error}"))
}
