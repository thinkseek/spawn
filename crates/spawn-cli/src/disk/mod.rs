//! Host disk room, RAM/disk inventory, placement checks, monitor, escalations, and `spawn storage disks`.

use std::time::Duration;

use spawn_core::command::CommandAction;

use crate::dispatch::Order;

mod inventory;
mod monitor;
#[cfg(test)]
mod tests;

#[cfg(test)]
use self::inventory as mounts;
#[cfg(test)]
use self::inventory as place;
#[cfg(test)]
use self::inventory as placement;
#[cfg(test)]
use self::inventory as ram;
#[cfg(test)]
use self::inventory as space;
#[cfg(test)]
use self::inventory as thresholds;
#[cfg(test)]
use self::monitor as escalate;
#[cfg(test)]
use self::monitor as report;

pub(crate) use inventory::{
    MountRole, Place, Reading, Thresholds, discover_disks, free_bytes, meminfo_bytes, space,
    statvfs,
};
pub(crate) use monitor::{
    Monitor, Tiers, USAGE, command, escalations, gate_room_escalations, report,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
pub(crate) const CHECK_EVERY: Duration = Duration::from_mins(1);
pub(crate) const RECOVERY_MARGIN: u64 = GIB;

pub(crate) fn gib(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let value = bytes as f64 / GIB as f64;
    format!("{value:.1} GiB")
}

pub(crate) fn hold_new_executions(orders: &mut Vec<Order>) -> usize {
    let before = orders.len();
    orders.retain(|o| {
        !matches!(
            o.action,
            CommandAction::Start { .. } | CommandAction::Resume { .. }
        )
    });
    before - orders.len()
}

fn printed(program: &str, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !output.status.success() {
        return Err(format!("{program}: {}", output.status));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("{program}: {e}"))
}
