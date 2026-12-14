#![cfg(test)]

//! The Bridge's retained guard cluster: shared in-memory fixtures
//! (`fakes`/`hosts`/`rig`) and the protected trust-guard contract
//! (`trust_guard`).

use super::config::BridgeConfig;
use super::input_rules::RESOLVE_PRINCIPAL;
use super::prompt_state::MAX_TRUST_GUARD_RETRIES;
use super::state::Bridge;

mod fakes;
mod hosts;
mod rig;
mod trust_guard;
