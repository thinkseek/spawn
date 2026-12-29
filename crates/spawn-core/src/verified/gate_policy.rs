#![forbid(unsafe_code)]
//! Verified gate policy verdict and suite selection re-exports from the sealed Cairn module.

pub use super::cairn_verified::{
    SpawnGatePolicyGateSuite, SpawnGatePolicyGateVerdict, spawn_gate_policy_evaluate_gate_policy,
    spawn_gate_policy_gate_suite_for,
};
