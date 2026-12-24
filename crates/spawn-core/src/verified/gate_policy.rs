#![forbid(unsafe_code)]
//! Verified A/B PR gate policy verdict re-exports from the sealed Cairn module.

pub use super::cairn_verified::{
    SpawnGatePolicyGateVerdict, spawn_gate_policy_evaluate_gate_policy,
};
