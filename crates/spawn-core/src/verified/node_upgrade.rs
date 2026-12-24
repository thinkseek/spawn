#![forbid(unsafe_code)]
//! Verified node upgrade monotonicity kernel re-exports from the sealed Cairn module.

pub use super::cairn_verified::{
    SpawnNodeUpgradeUpgradeDecision, spawn_node_upgrade_decide_upgrade,
};
