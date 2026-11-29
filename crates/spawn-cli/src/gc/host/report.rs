//! What the host sweep reports: where it looked, the memory pressure it ran
//! under, each candidate in the order judged with what was done with it,
//! and the totals; as JSON (the report's `host`) or as text.

use serde::Serialize;

use super::options::{HostPlan, RamRoot};
use super::rules::MemoryPressure;
use super::verdict::{GcDecision, GcItem, SkipReason};

/// One host sweep's summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::gc) struct HostGcOutcome {
    pub(in crate::gc) ram_root: RamRoot,
    pub(in crate::gc) tmp_roots: Vec<String>,
    pub(in crate::gc) worktree_root: Option<String>,
    pub(in crate::gc) memory_pressure: MemoryPressure,
    /// Every candidate, in the order judged: the RAM tier first.
    pub(in crate::gc) items: Vec<GcItem>,
    /// The bytes removed (`--apply`).
    pub(in crate::gc) reclaimed_bytes: u64,
    /// The bytes nothing keeps but the dry run: what `--apply` would
    /// remove now.
    pub(in crate::gc) reclaimable_bytes: u64,
}

impl HostGcOutcome {
    pub(super) fn new(
        plan: &HostPlan,
        memory_pressure: MemoryPressure,
        items: Vec<GcItem>,
    ) -> Self {
        let total = |pick: fn(&GcItem) -> Option<u64>| {
            items.iter().filter_map(pick).fold(0, u64::saturating_add)
        };
        let reclaimed_bytes = total(|item| match item.decision {
            GcDecision::Reclaim { bytes } => Some(bytes),
            GcDecision::Skip(_) => None,
        });
        let reclaimable_bytes = total(|item| {
            (item.decision == GcDecision::Skip(SkipReason::DryRun)).then_some(item.bytes)
        });
        Self {
            ram_root: plan.ram.clone(),
            tmp_roots: plan
                .tmp_roots
                .iter()
                .map(|root| root.display().to_string())
                .collect(),
            worktree_root: plan
                .worktree_root
                .as_ref()
                .map(|root| root.display().to_string()),
            memory_pressure,
            items,
            reclaimed_bytes,
            reclaimable_bytes,
        }
    }
}

/// `value`'s JSON name (a unit variant's `snake_case`), for the text.
fn name_of(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub(in crate::gc) fn print_host_report(outcome: &HostGcOutcome) {
    let ram_root = match &outcome.ram_root {
        RamRoot::Swept(root) => root.display().to_string(),
        RamRoot::Unavailable(why) => format!("none ({})", name_of(why)),
    };
    println!(
        "  host: memory_pressure={} ram_root={} tmp_roots={} worktree_root={} candidates={} reclaimed_bytes={} reclaimable_bytes={}",
        name_of(&outcome.memory_pressure),
        ram_root,
        if outcome.tmp_roots.is_empty() {
            "none".to_string()
        } else {
            outcome.tmp_roots.join(",")
        },
        outcome.worktree_root.as_deref().unwrap_or("none"),
        outcome.items.len(),
        outcome.reclaimed_bytes,
        outcome.reclaimable_bytes,
    );
    for item in &outcome.items {
        let verdict = match item.decision {
            GcDecision::Reclaim { bytes } => format!("reclaimed bytes={bytes}"),
            GcDecision::Skip(SkipReason::DryRun) => format!("would_reclaim bytes={}", item.bytes),
            GcDecision::Skip(reason) => format!("kept={} bytes={}", name_of(&reason), item.bytes),
        };
        println!("    {} {} {verdict}", name_of(&item.kind), item.path);
    }
}
