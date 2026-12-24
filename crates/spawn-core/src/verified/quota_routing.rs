#![forbid(unsafe_code)]
//! Verified local-quota routing admission kernel re-exports from the sealed Cairn module.

pub use super::cairn_verified::{
    SpawnQuotaRoutingQuotaAdmitVerdict, spawn_quota_routing_admit_node_quota,
};
